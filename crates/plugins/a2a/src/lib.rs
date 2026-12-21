//! Optional A2A v1 transport. Mercury owns admission, authorization and task state.
mod inbound;
mod outbound;
#[cfg(test)]
mod tests;

use a2a::{
    AgentCapabilities, AgentCard, AgentInterface, AgentSkill, HttpAuthSecurityScheme,
    SecurityScheme, TRANSPORT_PROTOCOL_JSONRPC,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Extension, Json, Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};
use mercury_gateway_core::peer_adapter::Adapter;
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, fs, path::Path, sync::Arc};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    inbound: Vec<Binding>,
    #[serde(default)]
    outbound: HashMap<String, outbound::Remote>,
    public_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    session_id: String,
    route_generation: u64,
    #[serde(default)]
    hosted_room: bool,
    #[serde(deserialize_with = "digest")]
    token_sha256: [u8; 32],
}

fn digest<'de, D: serde::Deserializer<'de>>(input: D) -> Result<[u8; 32], D::Error> {
    let encoded = String::deserialize(input)?;
    let invalid = || serde::de::Error::custom("expected a SHA-256 hex digest");
    if encoded.len() != 64 || !encoded.is_ascii() {
        return Err(invalid());
    }
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&encoded[2 * i..2 * i + 2], 16).map_err(|_| invalid())?;
    }
    Ok(bytes)
}

pub fn load(home: &Path, base: &str) -> Result<Adapter> {
    let file = match fs::File::open(home.join("a2a.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Adapter::default()),
        Err(error) => return Err(error.into()),
    };
    let config: Config = serde_json::from_reader(file).context("Invalid A2A profile settings")?;
    let mut adapter = Adapter::default();
    if !config.inbound.is_empty() {
        let mut seen = std::collections::HashSet::new();
        for peer in &config.inbound {
            ensure!(
                !peer.session_id.trim().is_empty() && peer.route_generation > 1,
                "A2A requires a handed-off session"
            );
            ensure!(
                seen.insert(peer.token_sha256),
                "A2A tokens must identify a single peer route"
            );
        }
        let card = card(base, config.public_url.as_deref())?;
        adapter.routes = Router::new()
            .route(
                "/.well-known/agent-card.json",
                get(move || async move { Json(card) }),
            )
            .route("/a2a", post(inbound::rpc))
            .layer(DefaultBodyLimit::max(512 * 1024))
            .layer(Extension(Arc::new(config.inbound)));
    }
    if !config.outbound.is_empty() {
        for (name, remote) in &config.outbound {
            ensure!(!name.trim().is_empty(), "Missing A2A peer name");
            remote.validate()?;
        }
        let peers = Arc::new(config.outbound);
        let home = Arc::new(home.to_path_buf());
        adapter.forward = Some(Box::new(move |request| {
            let peers = peers.clone();
            let home = home.clone();
            Box::pin(async move {
                let name = request["peer"].as_str().context("Missing peer")?;
                let remote = peers.get(name).context("Unknown peer")?;
                let method = request["method"].as_str().context("Missing method")?;
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                remote.forward(&home, method, params).await
            })
        }));
    }
    Ok(adapter)
}

fn card(base: &str, public_url: Option<&str>) -> Result<AgentCard> {
    // Match the sender's canonical URL while retaining the full profile mount.
    let base = reqwest::Url::parse(public_url.unwrap_or(base))?;
    ensure!(
        (public_url.is_none() || base.scheme() == "https")
            && base.username().is_empty()
            && base.password().is_none()
            && base.query().is_none()
            && base.fragment().is_none(),
        "A2A public_url must be an HTTPS profile URL"
    );
    let url = format!("{}/a2a", base.as_str().trim_end_matches('/'));
    let bearer = SecurityScheme::HttpAuth(HttpAuthSecurityScheme {
        scheme: "bearer".into(),
        bearer_format: None,
        description: None,
    });
    Ok(AgentCard {
        name: "Mercury".into(),
        description: "Text tasks on a delegated Mercury session".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        supported_interfaces: vec![AgentInterface::new(url, TRANSPORT_PROTOCOL_JSONRPC)],
        capabilities: AgentCapabilities::default(),
        default_input_modes: vec!["text/plain".into()],
        default_output_modes: vec!["text/plain".into()],
        skills: vec![AgentSkill {
            id: "chat".into(),
            name: "Chat".into(),
            description: "Send a text task to the assigned agent".into(),
            tags: vec!["chat".into()],
            examples: None,
            input_modes: None,
            output_modes: None,
            security_requirements: None,
        }],
        security_schemes: Some(HashMap::from([("bearer".into(), bearer)])),
        security_requirements: Some(vec![HashMap::from([("bearer".into(), vec![])])]),
        provider: None,
        documentation_url: None,
        icon_url: None,
        signatures: None,
    })
}
