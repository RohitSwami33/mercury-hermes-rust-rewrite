use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout};

struct Editor {
    process: tokio::process::Child,
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
}

impl Editor {
    async fn start(home: &Path) -> Self {
        let mut process = Command::new(BINARY)
            .args(["acp", "--data-dir"])
            .arg(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = process.stdin.take().unwrap();
        let output = BufReader::new(process.stdout.take().unwrap()).lines();
        let mut editor = Self {
            process,
            input,
            output,
        };
        editor
            .send(1, "initialize", json!({"protocolVersion":1}))
            .await;
        assert_eq!(editor.next().await["result"]["protocolVersion"], 1);
        editor
    }

    async fn next(&mut self) -> Value {
        let line = timeout(DEADLINE, self.output.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("adapter stopped");
        serde_json::from_str(&line).expect("stdout contains only ACP messages")
    }

    async fn send(&mut self, id: u32, method: &str, params: Value) {
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.input
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn disconnect_before_a_decision_retires_the_card_and_other_profiles_cannot_load_it() {
    let profile = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let app=Router::new().route("/v1/chat/completions",post(||async {
        let tool=json!({"index":0,"id":"attempt","type":"function","function":{
            "name":"write_file","arguments":json!({"path":"pending.txt","content":"test"}).to_string()}});
        let chunk=json!({"choices":[{"index":0,"delta":{"tool_calls":[tool]},"finish_reason":"tool_calls"}]});
        ([(header::CONTENT_TYPE,"text/event-stream")], format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    }));
    let provider = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (_process, owner) = start_owner_with_endpoint(profile.path(), None, &endpoint).await;
    let mut editor = Editor::start(profile.path()).await;
    editor
        .send(2, "session/new", json!({"cwd":work.path(),"mcpServers":[]}))
        .await;
    let opened = editor.next().await;
    let handle = opened["result"]["sessionId"].as_str().unwrap();
    let (native, _) = handle.rsplit_once('.').unwrap();
    editor
        .send(
            3,
            "session/prompt",
            json!({"sessionId":handle,"prompt":[{"type":"text","text":"propose edit"}]}),
        )
        .await;
    let update = editor.next().await;
    assert_eq!(update["params"]["update"]["kind"], "edit");
    let card = editor.next().await;
    assert_eq!(card["method"], "session/request_permission");
    assert_eq!(card["params"]["toolCall"]["toolCallId"], "attempt");

    let client = GatewayClient::default();
    owner.connect(&client).await.unwrap();
    let resume = || client.request("session.resume", json!({"session_id":native}));
    let before = resume().await.unwrap();
    assert_eq!(before["pending_approval"]["prompt_id"], card["id"]);
    editor.process.kill().await.unwrap();
    let after = timeout(DEADLINE, async {
        loop {
            let snap = resume().await.unwrap();
            if snap["running"] == false {
                break snap;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert!(after["pending_approval"].is_null());
    assert_eq!(
        after["info"]["cwd"],
        json!(work.path().canonicalize().unwrap())
    );
    let stale=client.request("approval.respond",json!({"session_id":native,
        "prompt_id":card["id"],"execution_generation":before["execution_generation"],"choice":"once"})).await;
    assert!(stale.is_err());
    assert!(!work.path().join("pending.txt").exists());
    client.close();
    let (_other_process, _owner) = start_owner(other.path(), None).await;
    let mut stranger = Editor::start(other.path()).await;
    stranger
        .send(
            4,
            "session/load",
            json!({"sessionId":handle,"cwd":work.path(),"mcpServers":[]}),
        )
        .await;
    assert_eq!(stranger.next().await["error"]["code"], -32602);
    provider.abort();
}
