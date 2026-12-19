//! Newline-delimited JSON-RPC on stdio, with one bounded frame in flight.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

const MAX_FRAME: u64 = 2 * 1024 * 1024;

pub async fn read(input: &mut (impl AsyncBufRead + Unpin)) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let count = input
        .take(MAX_FRAME + 1)
        .read_until(b'\n', &mut line)
        .await?;
    ensure!(count as u64 <= MAX_FRAME, "Input frame exceeds 2 MiB");
    Ok((count != 0).then_some(line))
}

pub fn reader(
    mut input: impl AsyncBufRead + Unpin + Send + 'static,
) -> mpsc::Receiver<Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        while let Some(line) = read(&mut input).await.transpose() {
            if tx.send(line).await.is_err() {
                break;
            }
        }
    });
    rx
}

pub async fn write(out: &mut (impl AsyncWrite + Unpin), value: &Value) -> Result<()> {
    let mut frame = serde_json::to_vec(value)?;
    frame.push(b'\n');
    out.write_all(&frame).await?;
    out.flush().await?;
    Ok(())
}

pub fn reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

pub fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub fn field<'a>(object: &'a Value, key: &str) -> Result<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Missing or empty {key}"))
}
