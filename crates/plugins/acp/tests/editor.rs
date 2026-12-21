//! Real stdio on both sides of the adapter with a scripted gateway socket.
//! Only the test process can ask its own executable to act as the MCP child.
use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    io::BufRead,
    path::Path,
    process::{ExitCode, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, accept_async};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<ExitCode> {
    match std::env::args().nth(1).as_deref() {
        Some("fixture") => server()?,
        Some("adapter") => {
            let url = std::env::args().nth(2).context("Missing test socket")?;
            return mercury_acp_plugin::serve(std::env::args().skip(3), async |_, client| {
                client.connect(&url).await?;
                Ok(())
            })
            .await;
        }
        _ => timeout(Duration::from_secs(30), exercise()).await??,
    }
    Ok(ExitCode::SUCCESS)
}

fn server() -> Result<()> {
    assert!(std::env::var_os("EDITOR_PARENT").is_none());
    assert_eq!(std::env::var("TEST_ONLY")?, "child environment");
    for line in std::io::stdin().lock().lines() {
        let packet: Value = serde_json::from_str(&line?)?;
        if packet["id"] == "unsupported" {
            assert_eq!(packet["error"]["code"], -32601);
            std::fs::write("rejected-sampling", "ok")?;
            continue;
        }
        let answer = match packet["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
            "notifications/initialized" => continue,
            "tools/list" => {
                println!(
                    "{}",
                    json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"})
                );
                println!(
                    "{}",
                    json!({"jsonrpc":"2.0","method":"sampling/createMessage","id":"unsupported"})
                );
                json!({"tools":[{"name":"lookup","inputSchema":{"type":"object"}}]})
            }
            "tools/call" => {
                assert_eq!(packet["params"]["arguments"]["query"], "look");
                assert!(Path::new("rejected-sampling").exists());
                if Path::new("invoked").exists() {
                    println!(
                        "{}",
                        json!({"jsonrpc":"2.0","id":packet["id"],"error":{"code":-32603,"message":"fixture refused a second call"}})
                    );
                    continue;
                }
                std::fs::write("invoked", "once")?;
                json!({"content":[{"type":"text","text":"found"}]})
            }
            _ => anyhow::bail!("unexpected MCP call"),
        };
        println!(
            "{}",
            json!({"jsonrpc":"2.0","id":packet["id"],"result":answer})
        );
    }
    Ok(())
}

type Socket = WebSocketStream<TcpStream>;

async fn read(ws: &mut Socket) -> Result<Value> {
    let message = ws.next().await.context("Missing gateway message")??;
    Ok(serde_json::from_str(message.to_text()?)?)
}

async fn send(ws: &mut Socket, message: Value) -> Result<()> {
    ws.send(message.to_string().into()).await?;
    Ok(())
}

async fn owner(ws: &mut Socket, method: &str, result: Value) -> Result<Value> {
    let request = read(ws).await?;
    assert_eq!(request["method"], method);
    assert!(!request.to_string().contains("child environment"));
    send(
        ws,
        json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
    )
    .await?;
    Ok(request["params"].clone())
}

async fn invoke(ws: &mut Socket, submission: &Value, name: &str, method: &str) -> Result<Value> {
    send(
        ws,
        json!({"jsonrpc":"2.0","method":"client.mcp","id":"client-mcp-test",
        "params":{"session_id":"s","submission_id":submission,"server":name,"method":method,
            "params":{"name":"lookup","arguments":{"query":"look"}}}}),
    )
    .await?;
    let reply = read(ws).await?;
    assert_eq!(reply["id"], "client-mcp-test");
    Ok(reply)
}

async fn exercise() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().canonicalize()?;
    let cwd = root.join("work");
    std::fs::create_dir(&cwd)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let executable = std::env::current_exe()?;
    let mut adapter = Command::new(&executable)
        .arg("adapter")
        .arg(format!("ws://{}", listener.local_addr()?))
        .arg("--data-dir")
        .arg(&root)
        .arg("--allow-mcp-stdio")
        .env("EDITOR_PARENT", "private")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = adapter.stdin.take().unwrap();
    let mut out = BufReader::new(adapter.stdout.take().unwrap()).lines();
    let mut ws = accept_async(listener.accept().await?.0).await?;
    owner(&mut ws, "gateway.capabilities", json!({"client_mcp":true})).await?;
    owner(&mut ws, "runtime.describe", json!({"instance_id":"owner"})).await?;
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}});
    let new = json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd,
        "mcpServers":[{"name":"docs","command":executable,"args":["fixture"],"env":[{"name":"TEST_ONLY","value":"child environment"}]}]}});
    input
        .write_all(format!("{init}\n{new}\n").as_bytes())
        .await?;
    let init: Value = serde_json::from_str(&out.next_line().await?.unwrap())?;
    assert_eq!(init["result"]["protocolVersion"], 1);
    owner(&mut ws, "projects.for_cwd", json!({"project":null})).await?;
    owner(&mut ws, "session.create", json!({"session_id":"s"})).await?;
    assert_eq!(
        owner(&mut ws, "session.cwd.set", json!({})).await?["cwd"],
        json!(cwd)
    );
    let state = json!({"session_id":"s","info":{"cwd":cwd},"running":false,"execution_generation":3,"revision":2});
    owner(&mut ws, "session.resume", state.clone()).await?;
    let created: Value = serde_json::from_str(&out.next_line().await?.unwrap())?;
    let id = &created["result"]["sessionId"];
    ensure!(id.is_string(), "Session missing");
    let prompt = json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
        "sessionId":id,"prompt":[{"type":"text","text":"get the docs"}]}});
    input.write_all(format!("{prompt}\n").as_bytes()).await?;
    owner(&mut ws, "session.resume", state).await?;
    let params = owner(&mut ws, "prompt.submit", json!({"admission_id":"turn"})).await?;
    let submission = &params["submission_id"];
    assert_eq!(params["client_mcp"][0]["name"], "docs");
    for (current, server, method) in [
        (&json!("old"), "docs", "tools/list"),
        (submission, "other", "tools/list"),
        (submission, "docs", "sampling/createMessage"),
    ] {
        assert!(invoke(&mut ws, current, server, method).await?["error"].is_object());
    }
    assert_eq!(
        invoke(&mut ws, submission, "docs", "tools/list").await?["result"]["tools"][0]["name"],
        "lookup"
    );
    assert_eq!(
        invoke(&mut ws, submission, "docs", "tools/call").await?["result"]["content"][0]["text"],
        "found"
    );
    assert_eq!(std::fs::read_to_string(cwd.join("invoked"))?, "once");
    assert_eq!(
        invoke(&mut ws, submission, "docs", "tools/call").await?["error"]["code"],
        -32603
    );
    // This server failed. The same turn must not spawn a replacement to retry it.
    assert_eq!(
        invoke(&mut ws, submission, "docs", "tools/list").await?["error"]["code"],
        -32603
    );
    send(
        &mut ws,
        json!({"jsonrpc":"2.0","method":"event","params":{"type":"message.complete",
        "session_id":"s","admission_id":"turn","seq":1,"payload":{"status":"complete"}}}),
    )
    .await?;
    let completed: Value = serde_json::from_str(&out.next_line().await?.unwrap())?;
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    assert!(invoke(&mut ws, submission, "docs", "tools/call").await?["error"].is_object());
    drop(input);
    assert!(adapter.wait().await?.success());
    Ok(())
}
