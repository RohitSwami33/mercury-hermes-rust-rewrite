#[path = "cli_admin/notes.rs"]
mod notes;
mod support;

use axum::{Router, http::header, routing::post};
use mercury_engine::settings::{MemoryProvider, ProfileSettings};
use mercury_gateway::{
    client::{ClientError, GatewayClient},
    owner::OwnerConnection,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Child, Command as OwnerCommand, Output, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, process::Command, sync::Notify, time::timeout};

const BINARY: &str = env!("CARGO_BIN_EXE_mercury-gateway");
const DEADLINE: Duration = Duration::from_secs(10);

struct OwnerProcess(Child);

impl Drop for OwnerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn start_owner(home: &Path, token_file: Option<&Path>) -> (OwnerProcess, OwnerConnection) {
    start_owner_with_endpoint(home, token_file, "http://127.0.0.1:1/v1").await
}

async fn start_owner_with_endpoint(
    home: &Path,
    token_file: Option<&Path>,
    base_url: &str,
) -> (OwnerProcess, OwnerConnection) {
    let mut command = OwnerCommand::new(BINARY);
    command
        .args(["gateway", "run", "--port", "0", "--data-dir"])
        .arg(home)
        .env("MERCURY_DATA_DIR", home)
        .env("MERCURY_BASE_URL", base_url)
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .env("MERCURY_MODEL", "admin-fixture")
        .env_remove("MERCURY_API_KEY")
        .env_remove("MERCURY_PROVIDER_KIND")
        .env_remove("MERCURY_GATEWAY_SERVER_TOKEN")
        .env_remove("MERCURY_DASHBOARD_PUBLIC_URL")
        .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_USERNAME")
        .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD")
        .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD_HASH")
        .env_remove("MERCURY_DASHBOARD_SESSION_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if let Some(token_file) = token_file {
        command.arg("--token-file").arg(token_file);
    } else {
        command.arg("--ephemeral-token");
    }
    let process = OwnerProcess(command.spawn().unwrap());
    let owner = support::wait_for_owner(home, DEADLINE).await;
    (process, owner)
}

fn admin() -> Command {
    let mut command = Command::new(BINARY);
    command
        .arg("admin")
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

fn local(home: &Path, profile: Option<&str>) -> Command {
    let mut command = admin();
    command.arg("--data-dir").arg(home);
    if let Some(profile) = profile {
        command.args(["--profile", profile]);
    }
    command
}

async fn invoke(mut command: Command, args: &[&str]) -> Output {
    timeout(DEADLINE, command.args(args).output())
        .await
        .unwrap_or_else(|_| panic!("admin {args:?} did not exit"))
        .unwrap()
}

fn parse_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|error| {
        panic!("Expected one JSON value, got {error}: {}", String::from_utf8_lossy(bytes))
    })
}

async fn success(command: Command, args: &[&str]) -> Value {
    let output = invoke(command, args).await;
    assert!(
        output.status.success(),
        "admin {args:?} exited {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    parse_json(&output.stdout)
}

fn assert_memory_provider(config: &Value, provider: &str) {
    let expected = json!(["memory_provider", provider]);
    let sections = config["result"]["sections"].as_array().unwrap();
    assert!(
        sections.iter().any(|section| section["rows"]
            .as_array()
            .is_some_and(|rows| rows.contains(&expected))),
        "expected {expected} in {config}",
    );
}

async fn admin_outcome(command: Command, args: &[&str]) -> Result<Value, Value> {
    let output = invoke(command, args).await;
    if output.status.success() {
        Ok(parse_json(&output.stdout))
    } else {
        Err(parse_json(&output.stderr))
    }
}

fn assert_admin_rpc_refusal(
    outcome: Result<Value, Value>,
    expected: &ClientError,
    code: i64,
    reason: &str,
) {
    let refusal = outcome.expect_err("admin unexpectedly succeeded");
    let ClientError::Rpc { code: native_code, message, data } = expected else {
        panic!("expected a native RPC refusal, got {expected}");
    };
    assert_eq!(*native_code, Some(code), "{expected}");
    assert_eq!(data["reason"], reason, "{expected}");
    let error = &refusal["error"];
    assert_eq!(error["stage"], "rpc", "{refusal}");
    assert_eq!(error["code"], code, "{refusal}");
    assert_eq!(error["message"].as_str(), Some(message.as_str()), "{refusal}");
    assert_eq!(&error["data"], data, "{refusal}");
}

async fn save_key(mut command: Command, slug: &str, input: &str) -> Output {
    use tokio::io::AsyncWriteExt;

    let mut child = command
        .args(["settings", "credentials", "save", slug, "--key-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).await.unwrap();
    let output = timeout(DEADLINE, child.wait_with_output()).await.unwrap().unwrap();
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("fixture-admin-private"));
    }
    output
}

#[tokio::test]
async fn admin_credentials_rotate_and_disconnect_only_the_selected_profile() {
    use mercury_engine::credentials::EndpointStore;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_default, _) = start_owner(root, None).await;
    success(local(root, None), &["profiles", "create", "--params", r#"{"name":"work"}"#]).await;
    let work_home = root.join("profiles").join("work");
    let (_work, _) = start_owner(&work_home, None).await;
    let work = || local(root, Some("work"));
    let status = success(work(), &["settings", "credentials", "status"]).await;
    assert_eq!(status["profile"], "work");
    assert_eq!(status["credentials"]["storage"], "owner_only_files");
    assert!(status["credentials"]["reason"].is_string());

    let first = save_key(local(root, None), "active", "fixture-admin-private-default\n").await;
    assert!(first.status.success());
    for value in ["fixture-admin-private-first\r\n", "fixture-admin-private-rotated"] {
        let saved = save_key(work(), "active", value).await;
        assert!(saved.status.success());
        let result = parse_json(&saved.stdout);
        assert_eq!(result["provider"]["authenticated"], true);
        assert_eq!(result["storage"], "owner_only");
        let store = EndpointStore::open(&work_home.join("providers")).unwrap();
        assert!(store.config("active").unwrap().api_key == value.trim());
    }

    let refused = save_key(work(), "unknown-fixture", "fixture-admin-private-refused").await;
    assert!(!refused.status.success());
    assert_eq!(parse_json(&refused.stderr)["error"]["reason"], "unknown_provider");
    let get = ["settings", "provider", "get"];
    let shown = success(work(), &get).await;
    assert_eq!(shown["has_key"], true);
    assert!(!shown.to_string().contains("fixture-admin-private"));

    let disconnect = ["settings", "credentials", "disconnect", "active"];
    assert_eq!(success(work(), &disconnect).await["disconnected"], true);
    assert_eq!(success(work(), &get).await["has_key"], false);
    let again = admin_outcome(work(), &disconnect).await.unwrap_err();
    assert_eq!(again["error"]["reason"], "no_credentials");
    let original = EndpointStore::open(&root.join("providers")).unwrap();
    assert!(original.config("active").unwrap().api_key == "fixture-admin-private-default");
}

#[tokio::test]
async fn admin_settings_change_only_the_selected_profile() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_default, _) = start_owner(root, None).await;
    let created = success(
        local(root, None),
        &["profiles", "create", "--params", r#"{"name":"work"}"#],
    )
    .await;
    assert_eq!(created["name"], "work");

    let profiles = success(local(root, None), &["profiles", "list"]).await;
    let names: Vec<_> = profiles["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|profile| profile["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["default", "work"]);
    let work_home = root.join("profiles").join("work");
    let (_work, _) = start_owner(&work_home, None).await;
    let work = || local(root, Some("work"));
    assert_memory_provider(&success(work(), &["settings", "show"]).await, "auto");

    success(
        work(),
        &["settings", "memory", "set", "--params", r#"{"provider":"off"}"#],
    )
    .await;
    assert_memory_provider(&success(work(), &["settings", "show"]).await, "off");
    assert_eq!(
        ProfileSettings::load(&work_home).unwrap().memory_provider,
        MemoryProvider::Off,
    );
    assert_memory_provider(
        &success(local(root, None), &["settings", "show"]).await,
        "auto",
    );
    assert_eq!(ProfileSettings::load(root).unwrap().memory_provider, MemoryProvider::Auto);
}

#[tokio::test]
async fn admin_lists_real_sessions_and_manages_routines() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let token_file = root.join("admin-token.txt");
    let (_process, owner) = start_owner(root, Some(&token_file)).await;
    let local = || local(root, None);

    let created = success(local(), &["command", "/new CLI review notes"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    let mut configured = admin();
    configured
        .arg("--url")
        .arg(owner.api_base_url())
        .arg("--token-file")
        .arg(&token_file);
    let listed = success(configured, &["sessions", "list"]).await;
    assert!(listed["sessions"].as_array().unwrap().iter().any(|session| {
        session["id"] == session_id && session["title"] == "CLI review notes"
    }), "created session missing from catalog: {listed}");

    let params = json!({"session_id": session_id}).to_string();
    let detail = success(local(), &["sessions", "get", "--params", &params]).await;
    assert_eq!(detail["stored_session_id"], session_id);
    assert_eq!(detail["title"], "CLI review notes");

    let missing = invoke(
        local(),
        &[
            "sessions",
            "get",
            "--params",
            r#"{"session_id":"01234567-89ab-cdef-0123-456789abcdef"}"#,
        ],
    )
    .await;
    assert!(!missing.status.success(), "missing session unexpectedly succeeded");
    let refusal = parse_json(&missing.stderr);
    let error = &refusal["error"];
    assert_eq!(error["stage"], "rpc");
    assert_eq!(error["code"], 4004);
    assert_eq!(error["data"]["reason"], "not_found");
    assert!(error["message"].as_str().unwrap().starts_with("Cannot open session:"));

    let added = success(
        local(),
        &[
            "routines",
            "create",
            "--params",
            r#"{"name":"review-reminder","schedule":"in 30m","prompt":"Summarize review notes"}"#,
        ],
    )
    .await;
    let job_id = added["job_id"].as_str().unwrap();
    let listed = success(local(), &["routines", "list"]).await;
    assert!(listed["jobs"].as_array().unwrap().iter().any(|job| {
        job["job_id"] == job_id
            && job["name"] == "review-reminder"
            && job["prompt_preview"] == "Summarize review notes"
    }), "created routine missing from schedule: {listed}");
    let params = json!({"name": job_id}).to_string();
    success(local(), &["routines", "remove", "--params", &params]).await;
    assert_eq!(success(local(), &["routines", "list"]).await["jobs"], json!([]));
}

#[tokio::test]
async fn admin_lists_cold_sessions_and_rejects_permanent_delete() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cli = || local(root, None);
    let (process, _) = start_owner(root, None).await;
    let created = success(cli(), &["command", "/new Saved conversation"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    drop(process);

    let (_process, owner) = start_owner(root, None).await;
    let native = GatewayClient::default();
    owner.connect(&native).await.unwrap();
    let stored = native.request("session.list", json!({"scope": "stored"})).await.unwrap();
    assert_eq!(stored["sessions"][0]["id"], session_id);
    let live = native.request("session.list", json!({"scope": "live"})).await.unwrap();
    assert_eq!(live["sessions"], json!([]), "the saved session should still be cold");

    assert_eq!(success(cli(), &["sessions", "list"]).await, stored);
    for scope in [r#"{"scope":"stored"}"#, r#"{"scope":null}"#] {
        assert_eq!(success(cli(), &["sessions", "list", "--params", scope]).await, stored);
    }
    assert_eq!(
        success(cli(), &["sessions", "list", "--params", r#"{"scope":"live"}"#]).await,
        live,
    );

    let params = json!({"session_id": session_id}).to_string();
    let archived = success(cli(), &["sessions", "archive", "--params", &params]).await;
    assert_eq!(archived["session"]["archived"], true);
    let archive = json!({"scope": "stored", "archive": "archived"});
    let before = native.request("session.list", archive.clone()).await.unwrap();
    assert_eq!(before["sessions"][0]["id"], session_id);
    assert_eq!(before["sessions"][0]["title"], "Saved conversation");
    let output = invoke(cli(), &["sessions", "delete", "--params", &params]).await;
    assert!(!output.status.success(), "admin unexpectedly accepted permanent deletion");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Unknown or incomplete admin command"),
        "{}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(native.request("session.list", archive).await.unwrap(), before);
    let restored = success(cli(), &["sessions", "restore", "--params", &params]).await;
    assert_eq!(restored["session"]["archived"], false);
}

#[tokio::test]
async fn admin_session_command_renames_only_the_selected_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_process, _) = start_owner(root, None).await;
    let cli = || local(root, None);

    let created = success(cli(), &["command", "/new Original title"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    let other = success(cli(), &["command", "/new Another conversation"]).await;
    let other_id = other["result"]["session_id"].as_str().unwrap();
    assert_ne!(session_id, other_id);

    let params = json!({"session_id": session_id}).to_string();
    let renamed = success(cli(), &["command", "/title First rename", "--params", &params]).await;
    assert_eq!(renamed["result"]["session_id"], session_id);
    assert_eq!(renamed["result"]["ok"], true);

    let listed = success(cli(), &["sessions", "list"]).await;
    let sessions = listed["sessions"].as_array().unwrap();
    for (id, title) in [(session_id, "First rename"), (other_id, "Another conversation")] {
        let session = sessions.iter().find(|session| session["id"] == id).unwrap();
        assert_eq!(session["title"], title, "stored title for {id}");
    }
}

#[tokio::test]
async fn admin_commands_with_stale_session_preserve_native_results() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("agent-settings.json"), r#"{"checkpoints_enabled":false}"#).unwrap();
    let (_process, owner) = start_owner(root, None).await;
    let cli = || local(root, None);
    let native = GatewayClient::default();
    owner.connect(&native).await.unwrap();
    let params = json!({"session_id": "01234567-89ab-cdef-0123-456789abcdef"});
    let raw = params.to_string();

    let version = native.request("slash.exec", json!({"command": "/version"})).await.unwrap();
    assert_eq!(success(cli(), &["command", "/version"]).await, version);
    assert_eq!(success(cli(), &["command", "/version", "--params", &raw]).await, version);

    for (command, code, reason) in [
        ("/version unexpected", -32602, "invalid_params"),
        ("/rollback", 4004, "unknown_command"),
    ] {
        let mut payload = params.clone();
        payload["command"] = json!(command);
        let expected = native.request("slash.exec", payload).await.unwrap_err();
        let outcome = admin_outcome(cli(), &["command", command, "--params", &raw]).await;
        assert_admin_rpc_refusal(outcome, &expected, code, reason);
    }

    // A plugin candidate reaches the attachment step; a stale selection cannot be resumed.
    let expected = native.request("session.resume", params).await.unwrap_err();
    let outcome = admin_outcome(
        cli(),
        &["command", "/no-such-admin-command", "--params", &raw],
    )
    .await;
    assert_admin_rpc_refusal(outcome, &expected, 4004, "not_found");
}

#[tokio::test]
async fn admin_session_command_preserves_gateway_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_process, _) = start_owner(root, None).await;

    for (params, code, reason) in [
        ("{}", -32602, "invalid_params"),
        (r#"{"session_id":42}"#, -32602, "invalid_params"),
        (r#"{"session_id":"01234567-89ab-cdef-0123-456789abcdef"}"#, 4004, "not_found"),
    ] {
        let output =
            invoke(local(root, None), &["command", "/title New title", "--params", params]).await;
        assert!(!output.status.success(), "admin unexpectedly accepted {params}");
        let refusal = parse_json(&output.stderr);
        let error = &refusal["error"];
        assert_eq!(error["stage"], "rpc");
        assert_eq!(error["code"], code);
        assert_eq!(error["data"]["reason"], reason);
    }
}

#[tokio::test]
async fn admin_plugin_candidate_refusals_follow_attached_owner() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_process, owner) = start_owner(root, None).await;
    let cli = || local(root, None);
    let created = success(cli(), &["command", "/new Plugin command refusals"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    let raw = json!({"session_id": session_id}).to_string();
    let command = "/no-such-admin-command";
    let native = GatewayClient::default();
    owner.connect(&native).await.unwrap();
    native
        .request("session.resume", json!({"session_id": session_id, "omit_messages": true}))
        .await
        .unwrap();

    let payload = json!({"session_id": session_id, "command": command});
    for (archived, code, reason) in [(false, 4004, "unknown_command"), (true, 4001, "session_archived")] {
        if archived {
            success(cli(), &["sessions", "archive", "--params", &raw]).await;
        }
        let expected = native.request("slash.exec", payload.clone()).await.unwrap_err();
        let outcome = admin_outcome(cli(), &["command", command, "--params", &raw]).await;
        assert_admin_rpc_refusal(outcome, &expected, code, reason);
    }

    let mut payload = json!({"session_id": session_id, "ref": {"profile_id": "other-profile"}});
    let raw = payload.to_string();
    payload["command"] = json!(command);
    let expected = native.request("slash.exec", payload).await.unwrap_err();
    let outcome = admin_outcome(cli(), &["command", command, "--params", &raw]).await;
    assert_admin_rpc_refusal(outcome, &expected, 4001, "unsupported_profile");
}

#[tokio::test]
async fn admin_discovers_commands_for_selected_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("agent-settings.json"), r#"{"checkpoints_enabled":true}"#).unwrap();
    let (_process, owner) = start_owner(root, None).await;
    let cli = || local(root, None);
    let created = success(cli(), &["command", "/new Command discovery"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    let params = json!({"session_id": session_id}).to_string();

    let native = GatewayClient::default();
    owner.connect(&native).await.unwrap();
    let resumed = native
        .request("session.resume", json!({"session_id": session_id, "omit_messages": true}))
        .await
        .unwrap();
    assert_eq!(resumed["session_id"], session_id);
    let control = native
        .request("commands.catalog", json!({"session_id": session_id}))
        .await
        .unwrap();
    let control_title = native
        .request("command.resolve", json!({"session_id": session_id, "name": "title"}))
        .await
        .unwrap();
    let control_alias = native
        .request("command.resolve", json!({"session_id": session_id, "name": "/ctx"}))
        .await
        .unwrap();
    let control_completion = native
        .request("command.complete", json!({"session_id": session_id, "prefix": ""}))
        .await
        .unwrap();

    assert_eq!(success(cli(), &["commands", "--params", &params]).await, control);
    assert_eq!(success(cli(), &["resolve", "title", "--params", &params]).await, control_title);
    assert_eq!(success(cli(), &["resolve", "/ctx", "--params", &params]).await, control_alias);
    assert_eq!(success(cli(), &["complete", "", "--params", &params]).await, control_completion);

    for (command, discovered) in [
        ("/help title", &control_title),
        ("/commands /ctx", &control_alias),
        ("/commands", &control),
    ] {
        let expected = native
            .request("slash.exec", json!({"session_id": session_id, "command": command}))
            .await
            .unwrap();
        assert_eq!(&expected["result"], discovered, "{command}");
        assert_eq!(
            success(cli(), &["command", command, "--params", &params]).await,
            expected,
            "{command}",
        );
    }
    assert_eq!(control_title["canonical"], "/title");
    assert_eq!(control_alias["canonical"], "/context");
    assert!(control["commands"].get("/rollback").is_some(), "checkpoint gate is enabled");
}

#[tokio::test]
async fn admin_selected_help_preserves_native_drain_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Router::new().route("/v1/chat/completions", post({
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        move || {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            async move {
                started.notify_one();
                release.notified().await;
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Released\"},",
                        "\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    ),
                )
            }
        }
    }));
    let provider = tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
    let (_process, owner) = start_owner_with_endpoint(root, None, &base_url).await;
    let native = GatewayClient::default();
    owner.connect(&native).await.unwrap();

    let admitted = GatewayClient::default();
    owner.connect(&admitted).await.unwrap();
    let active = tokio::spawn(async move {
        admitted.request("llm.oneshot", json!({"input": "Hold the owner open"})).await
    });
    timeout(DEADLINE, started.notified()).await.expect("model request did not start");
    owner.begin_drain(Duration::from_secs(30)).await.unwrap();

    let session_id = "01234567-89ab-cdef-0123-456789abcdef";
    let params = json!({"session_id": session_id});
    let raw = params.to_string();
    let missing = native.request("session.resume", params).await.unwrap_err();
    assert_eq!(missing.reason(), Some("not_found"));
    for command in ["/help title", "/commands"] {
        let expected = native
            .request("slash.exec", json!({"session_id": session_id, "command": command}))
            .await
            .unwrap_err();
        let outcome = admin_outcome(local(root, None), &["command", command, "--params", &raw]).await;
        assert_admin_rpc_refusal(outcome, &expected, 4001, "owner_draining");
    }
    release.notify_one();
    assert_eq!(timeout(DEADLINE, active).await.unwrap().unwrap().unwrap()["text"], "Released");
    provider.abort();
}

#[tokio::test]
async fn admin_session_discovery_preserves_native_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("agent-settings.json"), r#"{"checkpoints_enabled":false}"#).unwrap();
    let (_process, owner) = start_owner(root, None).await;
    let cli = || local(root, None);
    let native = GatewayClient::default();
    owner.connect(&native).await.unwrap();

    let nonexistent = "01234567-89ab-cdef-0123-456789abcdef";
    let missing_params = json!({"session_id": nonexistent});
    let missing = native
        .request("session.resume", missing_params.clone())
        .await
        .unwrap_err();
    let missing_params = missing_params.to_string();
    for (args, method, mut params) in [
        (&["commands"][..], "commands.catalog", json!({})),
        (&["resolve", "title"][..], "command.resolve", json!({"name": "title"})),
        (&["complete", "/ti"][..], "command.complete", json!({"prefix": "/ti"})),
        (&["command", "/help title"][..], "slash.exec", json!({"command": "/help title"})),
    ] {
        let profile = native.request(method, params.clone()).await.unwrap();
        assert_eq!(success(cli(), args).await, profile, "{method} without session_id");
        if method == "commands.catalog" {
            assert!(profile["commands"].get("/rollback").is_none(), "checkpoint gate is disabled");
        }

        params["session_id"] = Value::Null;
        let null = native.request(method, params.clone()).await.unwrap();
        assert_eq!(null, profile, "{method} native null session_id");
        let null_args = [args, &["--params", r#"{"session_id":null}"#]].concat();
        assert_eq!(success(cli(), &null_args).await, null, "{method} with null session_id");

        params["session_id"] = json!(42);
        let invalid = native.request(method, params).await.unwrap_err();
        let invalid_args = [args, &["--params", r#"{"session_id":42}"#]].concat();
        assert_admin_rpc_refusal(admin_outcome(cli(), &invalid_args).await, &invalid, -32602, "invalid_params");
        let missing_args = [args, &["--params", missing_params.as_str()]].concat();
        assert_admin_rpc_refusal(admin_outcome(cli(), &missing_args).await, &missing, 4004, "not_found");
    }

    for (key, selector, code, reason) in [
        ("profile", json!("other-profile"), 4001, "unsupported_profile"),
        ("profile_id", json!("other-profile"), 4001, "unsupported_profile"),
        ("ref", json!({"profile_id": "other-profile"}), 4001, "unsupported_profile"),
        ("ref", json!({"profile_id": 42}), -32602, "invalid_params"),
    ] {
        let mut params = json!({"session_id": nonexistent});
        params[key] = selector;
        let expected = native.request("commands.catalog", params.clone()).await.unwrap_err();
        let raw = params.to_string();
        let outcome = admin_outcome(cli(), &["commands", "--params", &raw]).await;
        assert_admin_rpc_refusal(outcome, &expected, code, reason);
    }

    let created = success(cli(), &["command", "/new Discovery refusals"]).await;
    let session_id = created["result"]["session_id"].as_str().unwrap();
    native
        .request("session.resume", json!({"session_id": session_id, "omit_messages": true}))
        .await
        .unwrap();
    let name = "/no-such-admin-command";
    let unknown = native
        .request("command.resolve", json!({"session_id": session_id, "name": name}))
        .await
        .unwrap_err();
    let params = json!({"session_id": session_id}).to_string();
    let outcome = admin_outcome(cli(), &["resolve", name, "--params", &params]).await;
    assert_admin_rpc_refusal(outcome, &unknown, 4004, "unknown_command");
}

#[cfg(feature = "acp")]
#[path = "cli_admin/acp.rs"]
mod acp;
