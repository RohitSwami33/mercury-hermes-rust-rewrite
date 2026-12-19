//! Optional Agent Client Protocol v1 adapter. The local owner remains
//! responsible for session storage, the model loop and permission decisions.
mod adapter;
mod identity;
mod mcp;
mod turn;
mod updates;
mod wire;

use adapter::{Editor, Owner};
use anyhow::{Context, Result, bail, ensure};
use mercury_gateway_core::client::{ClientMessage, ClientOptions, ConnectionState, GatewayClient};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};
use tokio::io::{AsyncWrite, BufReader};

const HELP: &str = "mercury-gateway acp --data-dir PATH [--allow-mcp-stdio]\nUse a running native profile gateway. Only trust editors allowed to start local programs with --allow-mcp-stdio.";

struct Options {
    root: PathBuf,
    allow_mcp: bool,
}

fn options(mut args: impl Iterator<Item = String>) -> Result<Option<Options>> {
    let mut root = None;
    let mut allow_mcp = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(None),
            "--data-dir" if root.is_none() => {
                root = Some(PathBuf::from(args.next().context(HELP)?))
            }
            "--allow-mcp-stdio" if !allow_mcp => allow_mcp = true,
            _ => bail!(HELP),
        }
    }
    let root = root.context(HELP)?.canonicalize()?;
    ensure!(root.is_dir(), "Choose a profile directory");
    Ok(Some(Options { root, allow_mcp }))
}

pub async fn serve(
    args: impl Iterator<Item = String>,
    connect: impl AsyncFnOnce(&Path, &GatewayClient) -> Result<()>,
) -> Result<ExitCode> {
    let Some(opts) = options(args)? else {
        eprintln!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    };
    let client = GatewayClient::new(ClientOptions {
        server_requests: true,
        ..Default::default()
    });
    connect(&opts.root, &client).await?;
    let events = client.subscribe();
    let mut editor = Editor::new(&client, &opts.root, opts.allow_mcp).await?;
    let lines = wire::reader(BufReader::new(tokio::io::stdin()));
    let result = run(&mut editor, lines, events, &mut tokio::io::stdout()).await;
    client.close();
    result?;
    Ok(ExitCode::SUCCESS)
}

async fn run(
    editor: &mut Editor<impl Owner>,
    mut input: tokio::sync::mpsc::Receiver<Result<Vec<u8>>>,
    mut events: tokio::sync::broadcast::Receiver<ClientMessage>,
    out: &mut (impl AsyncWrite + Unpin),
) -> Result<()> {
    loop {
        let replies = tokio::select! {
            frame = input.recv() => match frame {
                Some(line) => match serde_json::from_slice(&line?) {
                    Ok(message) => editor.receive(message).await?,
                    Err(_) => vec![wire::error(&Value::Null,-32700,"Invalid JSON")],
                },
                None => return Ok(()),
            },
            event = events.recv() => match event? {
                ClientMessage::Event(event) => editor.event(&event)?,
                ClientMessage::ServerRequest {method,params,response,replayed,..} => {
                    if replayed || method!="client.mcp" || editor.tool(&params,response.clone()).is_err() {
                        response.fail(-32601,"No matching editor turn")?;
                    }
                    Vec::new()
                }
                ClientMessage::State(ConnectionState::Open) => Vec::new(),
                ClientMessage::State(_) => bail!("Profile gateway disconnected"),
            }
        };
        for reply in replies {
            wire::write(out, &reply).await?;
        }
    }
}

fn initialize(id: &Value) -> Value {
    wire::reply(
        id,
        json!({
            "protocolVersion":1,"agentInfo":{"name":"mercury","version":env!("CARGO_PKG_VERSION")},
            "agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":false,"audio":false,"embeddedContext":false}},
            "authMethods":[]
        }),
    )
}

#[cfg(test)]
mod tests;
