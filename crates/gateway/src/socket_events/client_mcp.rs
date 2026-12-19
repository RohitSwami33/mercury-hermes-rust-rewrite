//! One-turn tool loans on a private local socket. The owner never accepts
//! executable paths, environment entries, or headers from a tool client.
use super::{SocketEvents, lock, schedule};
use anyhow::{Context, Result, ensure};
use mercury_engine::connector::ClientMcp;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Weak},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Requests {
    closed: CancellationToken,
    pending: HashMap<String, oneshot::Sender<Option<Value>>>,
}

impl Drop for Requests {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Server {
    name: String,
    fingerprint: String,
}

#[derive(Clone)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct ClientTurn {
    pub(crate) tools: Vec<ClientMcp>,
    socket: CancellationToken,
    stream: CancellationToken,
}

impl ClientTurn {
    pub(crate) fn watch(&self, turn: CancellationToken) -> tokio_util::task::AbortOnDropHandle<()> {
        let socket = self.socket.clone();
        let stream = self.stream.clone();
        if socket.is_cancelled() || stream.is_cancelled() {
            turn.cancel();
        }
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            tokio::select! {
                _ = socket.cancelled() => turn.cancel(),
                _ = stream.cancelled() => turn.cancel(),
                _ = turn.cancelled() => {}
            }
        }))
    }
}

pub(crate) fn bind(
    events: &Arc<SocketEvents>,
    socket: &CancellationToken,
    session: &str,
    submission: &str,
    config: &Value,
) -> Result<ClientTurn, &'static str> {
    let servers: Vec<Server> = serde_json::from_value(config.clone())
        .map_err(|_| "Expected client tool names and fingerprints")?;
    if servers.len() > 8 {
        return Err("At most eight client tool servers are supported");
    }
    let state = lock(&events.state);
    let stream = state
        .streams
        .get(session)
        .filter(|s| !s.overflowed)
        .ok_or("Attach to the session first")?;
    let route = Arc::new(Route {
        events: Arc::downgrade(events),
        socket: socket.clone(),
        closed: stream.requests.closed.clone(),
        generation: stream.generation,
        session: session.into(),
        submission: submission.into(),
    });
    let mut names = BTreeSet::new();
    let mut tools = Vec::new();
    for server in servers {
        validate(&server)?;
        if !names.insert(server.name.clone()) {
            return Err("Duplicate client tool server");
        }
        tools.push(route.bind(server));
    }
    Ok(ClientTurn {
        tools,
        socket: socket.clone(),
        stream: route.closed.clone(),
    })
}

fn validate(server: &Server) -> Result<(), &'static str> {
    if !(1..=20).contains(&server.name.len())
        || !server
            .name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("Invalid client tool server name");
    }
    if server.fingerprint.len() != 64 || !server.fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("Invalid client tool fingerprint");
    }
    Ok(())
}

struct Route {
    events: Weak<SocketEvents>,
    socket: CancellationToken,
    closed: CancellationToken,
    generation: u64,
    session: String,
    submission: String,
}

impl Route {
    fn bind(self: &Arc<Self>, server: Server) -> ClientMcp {
        let active = self.clone();
        let send = self.clone();
        let name = server.name.clone();
        ClientMcp {
            name: server.name,
            fingerprint: server.fingerprint,
            active: Arc::new(move || {
                !active.socket.is_cancelled() && !active.closed.is_cancelled()
            }),
            send: Arc::new(move |method, params| {
                let route = send.clone();
                let name = name.clone();
                Box::pin(async move { route.exchange(name, method, params).await })
            }),
        }
    }

    async fn exchange(&self, server: String, method: String, params: Value) -> Result<Value> {
        let events = self.events.upgrade().context("Client disconnected")?;
        let id = format!("client-mcp-{}", uuid::Uuid::new_v4().simple());
        let frame: Arc<str> = json!({
            "jsonrpc":"2.0", "id":id, "method":"client.mcp",
            "params":{"session_id":self.session, "submission_id":self.submission, "server":server,
                "method":method, "params":params}
        })
        .to_string()
        .into();
        let (tx, rx) = oneshot::channel();
        {
            let mut state = lock(&events.state);
            let stream = state
                .streams
                .get_mut(&self.session)
                .filter(|s| s.generation == self.generation)
                .context("Client session was replaced")?;
            ensure!(
                !self.socket.is_cancelled() && !self.closed.is_cancelled(),
                "Client disconnected"
            );
            ensure!(stream.accepts(frame.len()), "Client is not keeping up");
            ensure!(
                stream.requests.pending.len() < 8,
                "Too many pending client requests"
            );
            stream.requests.pending.insert(id.clone(), tx);
            stream.bytes += frame.len();
            stream.frames.push_back(frame);
            if schedule(&mut state, &self.session) {
                events.ready.notify_one();
            }
        }
        let _pending = Pending { route: self, id };
        tokio::select! {
            _ = self.socket.cancelled() => anyhow::bail!("Client disconnected"),
            result = rx => result.ok().flatten().context("Client tool request failed"),
        }
    }
}

// Timeouts and dropped model futures must retire the reply slot too.
struct Pending<'a> {
    route: &'a Route,
    id: String,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(events) = self.route.events.upgrade()
            && let Some(stream) = lock(&events.state).streams.get_mut(&self.route.session)
        {
            stream.requests.pending.remove(&self.id);
        }
    }
}

impl SocketEvents {
    pub(crate) fn consume_client_reply(&self, frame: &Value) -> bool {
        if frame.get("method").is_some() {
            return false;
        }
        let Some(id) = frame.get("id") else {
            return true;
        };
        let Some(id) = id.as_str().filter(|id| id.starts_with("client-mcp-")) else {
            return false;
        };
        if frame["jsonrpc"] != "2.0" {
            return false;
        }
        let mut state = lock(&self.state);
        if let Some(tx) = state
            .streams
            .values_mut()
            .find_map(|s| s.requests.pending.remove(id))
        {
            let result = frame.get("result").filter(|_| frame.get("error").is_none());
            let _ = tx.send(result.cloned());
        }
        true
    }
}

#[cfg(test)]
mod tests;
