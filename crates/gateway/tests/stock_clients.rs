mod support;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use mercury_engine::{Config, Entry, History, Status, Turn};
use mercury_gateway::{Gateway, GatewayConfig, RunningGateway};
use mercury_library::Library;
use reqwest::{Client, Response, StatusCode, header};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::timeout;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Error, Message, client::IntoClientRequest},
};

const HOST: &str = "mercury.example.test";
const ORIGIN: &str = "https://mercury.example.test";
const TOKEN: &str = "integration-fixture-deployment-token-0123456789";
const PASSWORD: &str = "fixture password";
const PASSWORD_HASH: &str =
    "scrypt$16384$8$1$c3RvY2stYmFzaWMtc2FsdA==$OX5lsHXQjMib0uHwIBN5MaaBKis7daCfi9Y/tqZVQ9A=";

fn http() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn value(response: Response) -> Value {
    response.error_for_status().unwrap().json().await.unwrap()
}

async fn password_gateway(home: &Path) -> RunningGateway {
    fs::write(home.join("config.yaml"), format!(
        "webapp:\n  public_url: {ORIGIN}/mercury\ndashboard:\n  basic_auth:\n    username: fixture\n    password_hash: {PASSWORD_HASH}\n",
    )).unwrap();
    Gateway::start(GatewayConfig::new(home, Config::from_env()))
        .await
        .unwrap()
}

fn login_body() -> Value {
    json!({"provider":"basic","username":"fixture","password":PASSWORD,"next":"//foreign.example"})
}

fn cookie(response: &Response) -> String {
    response.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

fn status(error: Error) -> u16 {
    match error {
        Error::Http(response) => response.status().as_u16(),
        error => panic!("Expected HTTP refusal, got {error}"),
    }
}

fn provision_password(
    home: &Path,
    username: Option<&str>,
    password: &str,
    shadow: Option<&str>,
) -> std::process::Output {
    use std::io::Write;
    let mut command = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    command
        .args(["gateway", "password", "--data-dir"])
        .arg(home)
        .arg("--password-stdin");
    if let Some(name) = username {
        command.args(["--username", name]);
    }
    for key in ["USERNAME", "PASSWORD", "PASSWORD_HASH"] {
        command.env_remove(format!("MERCURY_DASHBOARD_BASIC_AUTH_{key}"));
    }
    if let Some(key) = shadow {
        command.env(key, "override-fixture");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(password.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        assert!(!text.contains(password.trim_end()) && !text.contains("override-fixture"));
    }
    output
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_provisions_and_rotates_only_the_selected_published_password() {
    let home = TempDir::new().unwrap();
    let path = home.path().join("config.yaml");
    fs::write(
        &path,
        format!("webapp:\n  public_url: {ORIGIN}/mercury\nother: keep\n"),
    )
    .unwrap();
    let start = || Gateway::start(GatewayConfig::new(home.path(), Config::from_env()));
    let login = |base: String, password: &'static str| async move {
        http()
            .post(format!("{base}/auth/password-login"))
            .header("host", HOST)
            .header("origin", ORIGIN)
            .json(&json!({"provider":"basic","username":"operator","password":password}))
            .send()
            .await
            .unwrap()
    };
    let original = "first fixture pass";
    let new = "second fixture pass";
    assert!(
        provision_password(home.path(), Some("operator"), original, None)
            .status
            .success()
    );
    let gateway = start().await.unwrap();
    assert!(
        login(gateway.http_url(), original)
            .await
            .headers()
            .contains_key(header::SET_COOKIE)
    );
    gateway.shutdown().await.unwrap();
    let before = fs::read(&path).unwrap();
    let key = if cfg!(windows) {
        "mercury_dashboard_basic_auth_password"
    } else {
        "MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD"
    };
    assert!(
        !provision_password(home.path(), None, new, Some(key))
            .status
            .success()
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(
        provision_password(home.path(), None, new, None)
            .status
            .success()
    );
    let config = fs::read_to_string(&path).unwrap();
    assert!(config.contains("other: keep") && config.contains("scrypt$"));
    assert!(!config.contains(original) && !config.contains(new));
    let gateway = start().await.unwrap();
    assert_eq!(
        login(gateway.http_url(), original).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(
        login(gateway.http_url(), new)
            .await
            .headers()
            .contains_key(header::SET_COOKIE)
    );
    gateway.shutdown().await.unwrap();

    let shared = mercury_gateway::GatewayHost::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let mounted = shared
        .start_profile(GatewayConfig::new(home.path(), Config::from_env()))
        .await
        .unwrap();
    let output = provision_password(home.path(), None, original, None);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(&mounted.api_base_url()));
    assert_eq!(fs::read_to_string(&path).unwrap(), config);
    shared.shutdown().await.unwrap();
}

#[tokio::test]
async fn published_password_login_and_tickets_are_bound_to_profile_purpose_and_audience() {
    let home = TempDir::new().unwrap();
    let gateway = password_gateway(home.path()).await;
    let client = http();
    let base = gateway.http_url();
    let ws = gateway.websocket_url();

    let public_status = value(
        client
            .get(format!("{base}/api/status"))
            .header("host", HOST)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(public_status["auth_required"], true);
    assert!(public_status.get("install_id").is_none());

    for (host, token, expected) in [
        (HOST.to_string(), gateway.token(), StatusCode::UNAUTHORIZED),
        (
            gateway.address().to_string(),
            gateway.token(),
            StatusCode::OK,
        ),
    ] {
        let response = client
            .get(format!("{base}/api/profiles"))
            .header("host", host)
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let forged = client
        .get(format!("{base}/api/profiles"))
        .header("x-forwarded-host", HOST)
        .header("x-forwarded-proto", "https")
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let strange_host = client
        .get(format!("{base}/api/status"))
        .header("host", "other.example")
        .header("x-forwarded-host", HOST)
        .send()
        .await
        .unwrap();
    assert_eq!(strange_host.status(), StatusCode::FORBIDDEN);

    let login = client
        .post(format!("{base}/auth/password-login"))
        .header("host", HOST)
        .header("origin", ORIGIN)
        .json(&login_body())
        .send()
        .await
        .unwrap();
    let cookie_header = login.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie_header.contains("Path=/mercury"));
    assert!(cookie_header.contains("Secure; HttpOnly; SameSite=Lax"));
    let login_cookie = cookie(&login);
    assert_eq!(value(login).await["next"], "/mercury/");

    let identity = value(
        client
            .get(format!("{base}/api/auth/me"))
            .header("host", HOST)
            .header("cookie", &login_cookie)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(identity["user_id"], "fixture");
    let bad = client
        .get(format!("{base}/api/profiles"))
        .header("host", HOST)
        .bearer_auth(login_cookie.split_once('=').unwrap().1)
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);

    let foreign = client
        .post(format!("{base}/api/auth/ws-ticket?profile=foreign"))
        .header("host", HOST)
        .header("cookie", &login_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN);
    let mint = |path: &str| {
        client
            .post(format!("{base}{path}"))
            .header("host", HOST)
            .header("cookie", &login_cookie)
    };
    let chat = value(mint("/api/auth/ws-ticket").send().await.unwrap()).await;
    let ticket = chat["ticket"].as_str().unwrap();
    let local = format!("{ws}?ticket={ticket}");
    assert_eq!(status(connect_async(local).await.unwrap_err()), 401);

    let mut crossed = format!("{base}/api/host-terminal?ticket={ticket}")
        .replace("http:", "ws:")
        .into_client_request()
        .unwrap();
    crossed.headers_mut().insert("host", HOST.parse().unwrap());
    assert_eq!(status(connect_async(crossed).await.unwrap_err()), 401);

    let mut android = ws.as_str().into_client_request().unwrap();
    android.headers_mut().insert("host", HOST.parse().unwrap());
    android.headers_mut().insert(
        "sec-websocket-protocol",
        format!("hermes-gateway-v1, hermes-gateway-ticket.{ticket}")
            .parse()
            .unwrap(),
    );
    let (mut socket, handshake) = connect_async(android.clone()).await.unwrap();
    assert_eq!(
        handshake.headers()["sec-websocket-protocol"],
        "hermes-gateway-v1"
    );
    let ready: Value =
        serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ready["params"]["type"], "gateway.ready");
    socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":1,"method":"ping","params":{}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let pong: Value =
        serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(pong["result"]["pong"], true);
    assert_eq!(status(connect_async(android).await.unwrap_err()), 401);

    let terminal = value(
        mint("/api/webapp/socket-ticket?socket=host-terminal")
            .send()
            .await
            .unwrap(),
    )
    .await;
    let terminal_ticket = terminal["ticket"].as_str().unwrap();
    let mut wrong_purpose = format!("{ws}?ticket={terminal_ticket}")
        .into_client_request()
        .unwrap();
    wrong_purpose
        .headers_mut()
        .insert("host", HOST.parse().unwrap());
    assert_eq!(status(connect_async(wrong_purpose).await.unwrap_err()), 401);
    let mut wrong_origin = format!("{ws}?ticket={terminal_ticket}")
        .into_client_request()
        .unwrap();
    wrong_origin
        .headers_mut()
        .insert("host", HOST.parse().unwrap());
    wrong_origin
        .headers_mut()
        .insert("origin", "https://other.example".parse().unwrap());
    assert_eq!(status(connect_async(wrong_origin).await.unwrap_err()), 403);

    let multipart = "--test-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"fixture.txt\"\r\n\r\nhello\r\n--test-boundary--\r\n";
    let upload = |profile: &str| {
        client
            .post(format!("{base}/api/chat/file-upload?profile={profile}"))
            .header("host", HOST)
            .header(
                "content-type",
                "multipart/form-data; boundary=test-boundary",
            )
            .body(multipart)
    };
    assert_eq!(
        upload("default").send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        upload("foreign")
            .header("cookie", &login_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let staged = value(
        upload("default")
            .header("cookie", &login_cookie)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(staged["size"], 5);
    assert_eq!(
        fs::read_to_string(staged["staged_upload"]["path"].as_str().unwrap()).unwrap(),
        "hello"
    );

    let unused = value(mint("/api/auth/ws-ticket").send().await.unwrap()).await;
    let sign_out = client
        .post(format!("{base}/auth/logout"))
        .header("host", HOST)
        .header("cookie", &login_cookie)
        .send()
        .await
        .unwrap();
    assert!(sign_out.status().is_redirection());
    let closed = timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap();
    assert!(matches!(
        closed,
        Some(Ok(Message::Close(_))) | Some(Err(_)) | None
    ));
    let mut after_logout = format!("{ws}?ticket={}", unused["ticket"].as_str().unwrap())
        .into_client_request()
        .unwrap();
    after_logout
        .headers_mut()
        .insert("host", HOST.parse().unwrap());
    assert_eq!(status(connect_async(after_logout).await.unwrap_err()), 401);
    assert_eq!(
        mint("/api/auth/ws-ticket").send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stock_history_pages_are_read_only_and_use_canonical_rows() {
    let home = TempDir::new().unwrap();
    let library = Library::open(home.path()).unwrap();
    let summary = library
        .create_session(None, Some("Fixture conversation"))
        .unwrap();
    let id = &summary.id;
    let mut history = History::default();
    history.turns.push(Turn { message_times: vec![],
        prompt: "First".into(),
        model: "fixture".into(),
        context: String::new(),
        attachments: Vec::new(),
        status: Status::Complete,
        entries: vec![
            Entry::Assistant {
                continuation: None,
                text: "Second".into(),
                calls: Vec::new(),
            },
            Entry::Tool {
                content: None,
                id: "tool-use".into(),
                name: "fixture_tool".into(),
                approved: true,
                result: "Third".into(),
            },
        ],
    });
    mercury_engine::restore_conversation(&summary.directory, serde_json::to_value(&history).unwrap()).unwrap();
    let original = mercury_engine::conversation_json(&summary.directory).unwrap();
    let gateway = Gateway::start(GatewayConfig::new(home.path(), Config::from_env()))
        .await
        .unwrap();
    let client = http();
    let base = gateway.http_url();
    let get = |path: &str| {
        client
            .get(format!("{base}{path}"))
            .bearer_auth(gateway.token())
    };

    let profiles = value(get("/api/profiles").send().await.unwrap()).await;
    assert_eq!(profiles["profiles"][0]["name"], "default");
    let list = value(
        get("/api/profiles/sessions?profile=default&order=recent&limit=1")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(list["sessions"][0]["id"], *id);
    assert_eq!(list["sessions"][0]["message_count"], 3);
    assert_eq!(list["profile_totals"]["default"], 1);
    let sidebar = value(
        get("/api/profiles/sessions/sidebar?recents_profile=default")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(sidebar["recents"]["sessions"][0]["id"], *id);
    let messages = format!("/api/sessions/{id}/messages");
    let latest = value(
        get(&format!("{messages}?order=latest&limit=2"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let older = value(
        get(&format!("{messages}?order=latest&limit=2&offset=2"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let oldest = value(get(&format!("{messages}?limit=1")).send().await.unwrap()).await;
    let cursor = latest["pagination"]["next_cursor"].as_str().unwrap();
    assert_eq!(
        latest["pagination"],
        json!({"limit":2,"offset":0,"order":"latest","returned":2,"has_more":true,"next_cursor":cursor})
    );
    let previous = value(
        get(&format!("{messages}?order=latest&limit=2&before_cursor={cursor}"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(previous["messages"], older["messages"]);
    assert_eq!(
        previous["pagination"],
        json!({"limit":2,"offset":0,"order":"latest","returned":1,"has_more":false,"next_cursor":null})
    );
    assert_eq!(latest["messages"][0]["content"], "Second");
    assert_eq!(latest["messages"][1]["tool_name"], "fixture_tool");
    assert_eq!(latest["messages"][1]["id"], 3);
    assert_eq!(older["messages"], oldest["messages"]);
    assert_eq!(older["messages"][0]["id"], 1);
    assert_eq!(older["messages"][0]["content"], "First");
    assert_eq!(
        value(get(&messages).send().await.unwrap()).await["pagination"]["limit"],
        500
    );
    assert_eq!(
        value(
            get(&format!("{messages}?offset=99999"))
                .send()
                .await
                .unwrap()
        )
        .await["messages"],
        json!([])
    );
    assert_eq!(
        get(&format!("{messages}?profile=other"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get("/api/sessions/missing/messages")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(mercury_engine::conversation_json(&summary.directory).unwrap(), original);

    let ticket = value(
        client
            .post(format!("{base}/api/auth/ws-ticket"))
            .bearer_auth(gateway.token())
            .send()
            .await
            .unwrap(),
    )
    .await;
    let dial = format!(
        "{}?ticket={}",
        gateway.websocket_url(),
        ticket["ticket"].as_str().unwrap()
    );
    let (mut socket, _) = connect_async(dial).await.unwrap();
    socket.next().await.unwrap().unwrap();
    socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":1,"method":"session.resume","params":{"session_id":id}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let snapshot: Value =
        serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        snapshot["result"]["messages"][0]["message_id"],
        oldest["messages"][0]["message_id"]
    );
    assert_eq!(
        snapshot["result"]["messages"][2]["message_id"],
        latest["messages"][1]["message_id"]
    );
    // Mobile uses the same ticket and legacy socket for history and commands.
    for (method, params) in [
        ("profiles.list", json!({})),
        ("projects.tree", json!({})),
        ("commands.catalog", json!({"session_id":id})),
        ("complete.slash", json!({"session_id":id,"text":"/sta"})),
        ("slash.exec", json!({"session_id":id,"command":"/status"})),
        ("slash.exec", json!({"session_id":id,"command":"/reset"})),
    ] {
        let frame = json!({"jsonrpc":"2.0","id":2,"method":method,"params":params});
        socket.send(Message::Text(frame.to_string().into())).await.unwrap();
        let reply: Value = timeout(Duration::from_secs(5), async {
            loop {
                let frame = socket.next().await.unwrap().unwrap();
                let response: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                if response["id"] == 2 { break response; }
            }
        }).await.unwrap();
        if params["command"] == "/reset" {
            assert!(reply.get("error").is_some(), "{reply}");
            continue;
        }
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        let result = &reply["result"];
        match method {
            "profiles.list" => assert_eq!(result["profiles"].as_array().unwrap().len(), 1),
            "projects.tree" => assert!(result["projects"].is_array()),
            "commands.catalog" => {
                assert!(result["skills"].is_object());
                assert!(result["commands"].get("/status").is_some(), "{result}");
            }
            "complete.slash" => assert_eq!(result["items"][0]["text"], "/status"),
            _ => assert!(result.to_string().contains("Idle"), "{result}"),
        }
    }
    socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_password_pkce_has_one_time_codes_and_distinct_refresh_credentials() {
    let home = TempDir::new().unwrap();
    let gateway = password_gateway(home.path()).await;
    let client = http();
    let base = gateway.http_url();
    let verifier = "different-synthetic-characters-for-pkce-verification";
    let challenge = URL_SAFE_NO_PAD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        verifier.as_bytes(),
    ));
    let query = [
        ("provider", "basic"),
        ("redirect_uri", "http://127.0.0.1:42424/callback"),
        ("state", "fixture-state"),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];
    let authorize = client
        .get(format!("{base}/auth/native/authorize"))
        .header("host", HOST)
        .query(&query)
        .send()
        .await
        .unwrap();
    assert!(authorize.status().is_redirection());
    let login = client
        .post(format!("{base}/auth/password-login"))
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("cookie", cookie(&authorize))
        .json(&login_body())
        .send()
        .await
        .unwrap();
    let result = value(login).await;
    let redirect = reqwest::Url::parse(result["next"].as_str().unwrap()).unwrap();
    assert_eq!(redirect.host_str(), Some("127.0.0.1"));
    let query: std::collections::HashMap<_, _> = redirect.query_pairs().collect();
    assert_eq!(query["state"], "fixture-state");
    let code = &query["code"];
    let redeem = || {
        client
            .post(format!("{base}/auth/native/token"))
            .header("host", HOST)
            .json(&json!({"code":code,"code_verifier":verifier}))
    };
    let tokens = value(redeem().send().await.unwrap()).await;
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(
        redeem().send().await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let refresh = tokens["refresh_token"].as_str().unwrap();
    let bearer = tokens["access_token"].as_str().unwrap();
    let profile = |token: &str| {
        client
            .get(format!("{base}/api/profiles"))
            .header("host", HOST)
            .bearer_auth(token)
    };
    assert_eq!(
        profile(bearer).send().await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        profile(refresh).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let rotate = |token: &str| {
        client
            .post(format!("{base}/auth/native/refresh"))
            .header("host", HOST)
            .json(&json!({"refresh_token":token}))
    };
    assert_eq!(
        rotate(bearer).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let renewed = value(rotate(refresh).send().await.unwrap()).await;
    assert_ne!(renewed["refresh_token"], refresh);
    assert_eq!(
        rotate(refresh).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    // A refresh retires the access token it replaces.
    assert_eq!(
        profile(bearer).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    // A long-lived client that renews many times never fills the sign-in table.
    let mut current = renewed["refresh_token"].as_str().unwrap().to_owned();
    for _ in 0..600 {
        let response = rotate(&current).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        current = value(response).await["refresh_token"]
            .as_str()
            .unwrap()
            .to_owned();
    }
    let last = value(rotate(&current).send().await.unwrap()).await;
    assert_eq!(
        profile(last["access_token"].as_str().unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    gateway.shutdown().await.unwrap();
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn published_deployment_token_authenticates_stock_desktop_and_tickets() {
    let home = TempDir::new().unwrap();
    let root = home.path();
    let token_file = tempfile::NamedTempFile::new_in(root).unwrap();
    fs::write(token_file.path(), format!("\u{feff}{TOKEN}\n")).unwrap();
    let _process = Process(
        Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(root)
            .env("MERCURY_DASHBOARD_PUBLIC_URL", ORIGIN)
            .env(
                "MERCURY_DASHBOARD_SESSION_TOKEN",
                format!("file:{}", token_file.path().display()),
            )
            .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_USERNAME")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let local = support::wait_for_owner(root, Duration::from_secs(15)).await;
    let client = http();
    let base = &local.origin;
    let ws = format!("{}/api/ws", base.replacen("http:", "ws:", 1));
    let providers = value(
        client
            .get(format!("{base}/api/auth/providers"))
            .header("host", HOST)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(providers["providers"], json!([]));
    let identity = value(
        client
            .get(format!("{base}/api/auth/me"))
            .header("host", HOST)
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(identity["provider"], "session-token");
    assert_eq!(
        client
            .get(format!("{base}/api/auth/me"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let mut direct = format!("{ws}?token={TOKEN}").into_client_request().unwrap();
    direct.headers_mut().insert("host", HOST.parse().unwrap());
    assert_eq!(status(connect_async(direct).await.unwrap_err()), 401);

    let desktop_request = |token: &str| {
        let mut request = format!("{ws}?token={token}").into_client_request().unwrap();
        request.headers_mut().insert("host", HOST.parse().unwrap());
        request.headers_mut().insert("origin", "file://".parse().unwrap());
        request
    };
    let owner_token = local.local_token().await.unwrap();
    assert_eq!(
        status(connect_async(desktop_request(&owner_token)).await.unwrap_err()),
        403
    );
    let mut browser = desktop_request(TOKEN);
    browser.headers_mut().insert("origin", ORIGIN.parse().unwrap());
    assert_eq!(status(connect_async(browser).await.unwrap_err()), 401);
    let mut mixed = desktop_request(TOKEN);
    mixed.headers_mut().insert("x-hermes-session-token", TOKEN.parse().unwrap());
    assert_eq!(status(connect_async(mixed).await.unwrap_err()), 403);
    let mut native = desktop_request(TOKEN);
    native.headers_mut().insert("sec-websocket-protocol", "hermes-gateway-v1".parse().unwrap());
    assert_eq!(status(connect_async(native).await.unwrap_err()), 403);
    let rest_from_file = client
        .get(format!("{base}/api/auth/me"))
        .header("host", HOST)
        .header("origin", "file://")
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(rest_from_file.status(), StatusCode::FORBIDDEN);

    let (mut desktop, _) = connect_async(desktop_request(TOKEN)).await.unwrap();
    let frame = timeout(Duration::from_secs(5), desktop.next()).await.unwrap().unwrap().unwrap();
    let ready: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(ready["params"]["type"], "gateway.ready");
    assert_eq!(ready["params"]["payload"]["session_authority"], false);
    assert_eq!(ready["params"]["payload"]["actor_id"], "session-token:deployment-token");
    desktop.close(None).await.unwrap();

    let ticket = value(
        client
            .post(format!("{base}/api/auth/ws-ticket"))
            .header("host", HOST)
            .header("x-hermes-session-token", TOKEN)
            .header("authorization", "Basic cHJveHk6Zml4dHVyZQ==")
            .send()
            .await
            .unwrap(),
    )
    .await;
    let mut desktop = format!("{ws}?ticket={}", ticket["ticket"].as_str().unwrap())
        .into_client_request()
        .unwrap();
    desktop.headers_mut().insert("host", HOST.parse().unwrap());
    let (mut socket, _) = connect_async(desktop).await.unwrap();
    socket.close(None).await.unwrap();
}

mod openai_compat {
    use axum::{Json, Router, http::header, response::Response, routing::post};
    use mercury_engine::Config;
    use mercury_gateway::{Gateway, GatewayConfig, RunningGateway};
    use mercury_library::Library;
    use serde_json::{Value, json};
    use std::{
        net::SocketAddr,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };
    use tempfile::TempDir;
    use tokio::task::JoinHandle;

    const MODEL: &str = "openai-fixture-model";
    const REPLY: &str = "Fixture reply.";

    struct Provider {
        address: SocketAddr,
        requests: Arc<AtomicUsize>,
        bodies: Arc<Mutex<Vec<Value>>>,
        task: JoinHandle<()>,
    }

    impl Provider {
        async fn start() -> Self {
            Self::start_gated(Arc::new(AtomicBool::new(true))).await
        }

        /// A provider whose completions wait until the returned flag is set:
        /// a turn stays in flight while a test drives a concurrent retry.
        async fn start_gated(release: Arc<AtomicBool>) -> Self {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let requests = Arc::new(AtomicUsize::new(0));
            let observed_requests = Arc::clone(&requests);
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let observed_bodies = Arc::clone(&bodies);
            let task = tokio::spawn(async move {
                async fn complete(
                    axum::extract::State((requests, bodies, release)): axum::extract::State<(
                        Arc<AtomicUsize>,
                        Arc<Mutex<Vec<Value>>>,
                        Arc<AtomicBool>,
                    )>,
                    Json(request): Json<Value>,
                ) -> Response {
                    requests.fetch_add(1, Ordering::Relaxed);
                    bodies.lock().unwrap().push(request.clone());
                    while !release.load(Ordering::Relaxed) {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    let joined = request["messages"]
                        .as_array()
                        .map(|messages| {
                            messages
                                .iter()
                                .filter_map(|message| message["content"].as_str())
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    let mut body = format!(
                        "data: {}\n\n",
                        json!({
                            "choices": [{
                                "index": 0,
                                "delta": {"content": REPLY},
                                "finish_reason": "stop",
                            }]
                        })
                    );
                    if !joined.contains("no-usage-sentinel") {
                        body.push_str(&format!(
                            "data: {}\n\n",
                            json!({
                                "choices": [],
                                "usage": {
                                    "prompt_tokens": 11,
                                    "completion_tokens": 5,
                                    "total_tokens": 16,
                                },
                            })
                        ));
                    }
                    body.push_str("data: [DONE]\n\n");
                    axum::response::Response::builder()
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                }

                axum::serve(
                    listener,
                    Router::new()
                        .route("/v1/chat/completions", post(complete))
                        .with_state((observed_requests, observed_bodies, release)),
                )
                .await
                .unwrap();
            });
            Self {
                address,
                requests,
                bodies,
                task,
            }
        }

        fn config(&self) -> Config {
            Config {
                base_url: format!("http://{}/v1", self.address),
                model: MODEL.into(),
                api_key: String::new(),
                ..Default::default()
            }
        }

        fn provider_messages(&self) -> String {
            let bodies = self.bodies.lock().unwrap();
            bodies
                .last()
                .and_then(|body| body["messages"].as_array())
                .map(|messages| {
                    messages
                        .iter()
                        .filter_map(|message| message["content"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n---\n")
                })
                .unwrap_or_default()
        }
    }

    impl Drop for Provider {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn http() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    async fn launch(home: &std::path::Path, provider: &Provider) -> RunningGateway {
        let mut config = GatewayConfig::new(home, provider.config());
        config.openai_server = true;
        Gateway::start(config)
            .await
            .unwrap()
    }

    fn assert_openai_error(body: &Value, err_type: &str) {
        assert_eq!(body["error"]["type"], err_type, "{body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "{body}"
        );
        assert!(body["error"].get("code").is_some(), "{body}");
        assert!(body["error"].get("param").is_some(), "{body}");
    }

    #[tokio::test]
    async fn models_list_and_retrieve_require_the_gateway_credential() {
        let home = TempDir::new().unwrap();
        let provider = Provider::start().await;
        let gateway = launch(home.path(), &provider).await;
        let client = http();

        let listed = client
            .get(format!("{}/v1/models", gateway.http_url()))
            .bearer_auth(gateway.token())
            .send()
            .await
            .unwrap();
        assert_eq!(listed.status(), reqwest::StatusCode::OK);
        let listed: Value = listed.json().await.unwrap();
        assert_eq!(listed["object"], "list");
        let models = listed["data"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], MODEL);
        assert_eq!(models[0]["object"], "model");
        assert_eq!(models[0]["owned_by"], "mercury");
        assert_eq!(models[0]["root"], MODEL);
        assert_eq!(models[0]["parent"], Value::Null);
        assert!(
            models[0]["created"]
                .as_u64()
                .is_some_and(|created| created > 0)
        );

        let retrieved = client
            .get(format!("{}/v1/models/{MODEL}", gateway.http_url()))
            .bearer_auth(gateway.token())
            .send()
            .await
            .unwrap();
        assert_eq!(retrieved.status(), reqwest::StatusCode::OK);
        assert_eq!(retrieved.json::<Value>().await.unwrap()["id"], MODEL);

        let missing = client
            .get(format!("{}/v1/models/no-such-model", gateway.http_url()))
            .bearer_auth(gateway.token())
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
        let missing: Value = missing.json().await.unwrap();
        assert_openai_error(&missing, "invalid_request_error");
        assert_eq!(missing["error"]["code"], "model_not_found");

        for request in [
            client.get(format!("{}/v1/models", gateway.http_url())),
            client
                .get(format!("{}/v1/models", gateway.http_url()))
                .bearer_auth("not-the-token"),
            client
                .post(format!("{}/v1/chat/completions", gateway.http_url()))
                .json(&json!({"messages": [{"role": "user", "content": "hi"}]})),
        ] {
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
            let body: Value = response.json().await.unwrap();
            assert_openai_error(&body, "authentication_error");
            assert_eq!(body["error"]["code"], "invalid_api_key");
        }
        assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn chat_completions_runs_one_unattended_turn_with_usage() {
        let home = TempDir::new().unwrap();
        let provider = Provider::start().await;
        let gateway = launch(home.path(), &provider).await;
        let client = http();

        let response = client
            .post(format!("{}/v1/chat/completions", gateway.http_url()))
            .bearer_auth(gateway.token())
            .json(&json!({
                "model": MODEL,
                "messages": [
                    {"role": "system", "content": "system-sentinel"},
                    {"role": "user", "content": "first question"},
                    {"role": "assistant", "content": "first answer-sentinel"},
                    {"role": "user", "content": "second question"},
                ],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let session_header = response
            .headers()
            .get("x-hermes-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        assert!(session_header.is_some_and(|id| !id.is_empty()));
        let completion: Value = response.json().await.unwrap();
        assert_eq!(completion["object"], "chat.completion");
        assert!(
            completion["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("chatcmpl-"))
        );
        assert_eq!(completion["model"], MODEL);
        assert_eq!(completion["choices"][0]["message"]["role"], "assistant");
        assert_eq!(completion["choices"][0]["message"]["content"], REPLY);
        assert_eq!(completion["choices"][0]["finish_reason"], "stop");
        assert_eq!(completion["usage"]["prompt_tokens"], 11);
        assert_eq!(completion["usage"]["completion_tokens"], 5);
        assert_eq!(completion["usage"]["total_tokens"], 16);
        assert!(provider.requests.load(Ordering::Relaxed) >= 1);

        // The seeded first exchange and the prepended system text reached the
        // provider as conversation history and prompt respectively.
        let seen = provider.provider_messages();
        assert!(
            seen.contains("first answer-sentinel"),
            "provider saw:\n{seen}"
        );
        assert!(seen.contains("system-sentinel"), "provider saw:\n{seen}");
        assert!(seen.contains("second question"), "provider saw:\n{seen}");

        // Without a usage report from the provider, usage is omitted, not zeroed.
        let no_usage = client
            .post(format!("{}/v1/chat/completions", gateway.http_url()))
            .bearer_auth(gateway.token())
            .json(&json!({
                "messages": [{"role": "user", "content": "no-usage-sentinel please"}],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(no_usage.status(), reqwest::StatusCode::OK);
        let completion: Value = no_usage.json().await.unwrap();
        assert_eq!(completion["choices"][0]["message"]["content"], REPLY);
        assert!(completion.get("usage").is_none(), "{completion}");

        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn chat_completions_rejects_bad_requests_without_calling_the_provider() {
        let home = TempDir::new().unwrap();
        let provider = Provider::start().await;
        let gateway = launch(home.path(), &provider).await;
        let client = http();
        let url = format!("{}/v1/chat/completions", gateway.http_url());

        // Malformed JSON.
        let response = client
            .post(&url)
            .bearer_auth(gateway.token())
            .header("content-type", "application/json")
            .body("{not json")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let body: Value = response.json().await.unwrap();
        assert_openai_error(&body, "invalid_request_error");
        assert_eq!(body["error"]["code"], "invalid_json");

        let cases: Vec<(Value, reqwest::StatusCode, &str)> = vec![
            (
                json!({"messages": []}),
                reqwest::StatusCode::BAD_REQUEST,
                "messages",
            ),
            (
                json!({"messages": [{"role": "assistant", "content": "tail"}]}),
                reqwest::StatusCode::BAD_REQUEST,
                "messages",
            ),
            (
                json!({"model": "other-model", "messages": [{"role": "user", "content": "hi"}]}),
                reqwest::StatusCode::NOT_FOUND,
                "model",
            ),
            (
                json!({"stream": true, "messages": [{"role": "user", "content": "hi"}]}),
                reqwest::StatusCode::BAD_REQUEST,
                "stream",
            ),
            (
                json!({
                    "tools": [{"type": "function", "function": {"name": "f"}}],
                    "messages": [{"role": "user", "content": "hi"}],
                }),
                reqwest::StatusCode::BAD_REQUEST,
                "tools",
            ),
        ];
        for (payload, status, param) in cases {
            let response = client
                .post(&url)
                .bearer_auth(gateway.token())
                .json(&payload)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{payload}");
            let body: Value = response.json().await.unwrap();
            assert_openai_error(&body, "invalid_request_error");
            assert_eq!(body["error"]["param"], param, "{body}");
        }
        assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn chat_completions_continues_the_session_named_by_header() {
        let home = TempDir::new().unwrap();
        let library = Library::open(home.path()).unwrap();
        let native_session = library
            .create_session(None, Some("Native continuation fixture"))
            .unwrap();
        let provider = Provider::start().await;
        let gateway = launch(home.path(), &provider).await;
        let client = http();
        let url = format!("{}/v1/chat/completions", gateway.http_url());
        let chat = |session_id: Option<&str>| {
            let mut request = client
                .post(&url)
                .bearer_auth(gateway.token())
                .json(&json!({"messages": [{"role": "user", "content": "continue please"}]}));
            if let Some(id) = session_id {
                request = request.header("x-hermes-session-id", id);
            }
            request
        };

        // A header-less call creates an adapter session and returns its ID.
        let first = chat(None).send().await.unwrap();
        assert_eq!(first.status(), reqwest::StatusCode::OK);
        let adapter_session = first
            .headers()
            .get("x-hermes-session-id")
            .and_then(|value| value.to_str().ok())
            .unwrap()
            .to_owned();
        let completion: Value = first.json().await.unwrap();
        assert_eq!(completion["choices"][0]["message"]["content"], REPLY);

        // Continuing that adapter session works and stays on it.
        let continued = chat(Some(&adapter_session)).send().await.unwrap();
        assert_eq!(continued.status(), reqwest::StatusCode::OK);
        assert_eq!(
            continued
                .headers()
                .get("x-hermes-session-id")
                .and_then(|value| value.to_str().ok()),
            Some(adapter_session.as_str())
        );

        // A natively-created session cannot be continued through the adapter.
        let refused = chat(Some(&native_session.id)).send().await.unwrap();
        assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
        let body: Value = refused.json().await.unwrap();
        assert_openai_error(&body, "permission_error");
        assert_eq!(body["error"]["code"], "session_not_continuable");

        let missing = chat(Some("no-such-session")).send().await.unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
        let body: Value = missing.json().await.unwrap();
        assert_openai_error(&body, "invalid_request_error");
        assert_eq!(body["error"]["code"], "session_not_found");

        gateway.shutdown().await.unwrap();
    }

    fn idempotent_payload() -> Value {
        json!({
            "model": MODEL,
            "messages": [
                {"role": "user", "content": "first question-sentinel"},
                {"role": "assistant", "content": "first answer-sentinel"},
                {"role": "user", "content": "second question"},
            ],
        })
    }

    async fn wait_for_provider_requests(provider: &Provider, expected: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while provider.requests.load(Ordering::Relaxed) < expected {
            assert!(std::time::Instant::now() < deadline, "provider never saw {expected} requests");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Continue `session_id` with a ping so the provider's next request carries
    /// the whole transcript; returns that request's joined message texts.
    async fn transcript_seen_by_provider(
        client: &reqwest::Client,
        gateway: &RunningGateway,
        provider: &Provider,
        session_id: &str,
    ) -> String {
        let response = client
            .post(format!("{}/v1/chat/completions", gateway.http_url()))
            .bearer_auth(gateway.token())
            .header("x-hermes-session-id", session_id)
            .json(&json!({"messages": [{"role": "user", "content": "ping for transcript"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        provider.provider_messages()
    }

    #[tokio::test]
    async fn idempotency_key_retry_after_completion_replays_without_duplicating_history() {
        let home = TempDir::new().unwrap();
        let provider = Provider::start().await;
        let gateway = launch(home.path(), &provider).await;
        let client = http();
        let url = format!("{}/v1/chat/completions", gateway.http_url());
        let token = gateway.token().to_owned();
        let send = |client: reqwest::Client| {
            let url = url.clone();
            let token = token.clone();
            async move {
                client
                    .post(&url)
                    .bearer_auth(token)
                    .header("Idempotency-Key", "retry-after-key")
                    .json(&idempotent_payload())
                    .send()
                    .await
                    .unwrap()
            }
        };

        let first = send(client.clone()).await;
        assert_eq!(first.status(), reqwest::StatusCode::OK);
        let session_id = first
            .headers()
            .get("x-hermes-session-id")
            .and_then(|value| value.to_str().ok())
            .unwrap()
            .to_owned();
        let body: Value = first.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], REPLY);
        let calls_after_first = provider.requests.load(Ordering::Relaxed);

        // The identical retry replays the settled receipt: no new provider
        // call, and the seeded pair is not appended a second time.
        let retry = send(client.clone()).await;
        assert_eq!(retry.status(), reqwest::StatusCode::OK);
        let body: Value = retry.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], REPLY);
        assert_eq!(
            provider.requests.load(Ordering::Relaxed),
            calls_after_first,
            "retry must not call the provider again"
        );

        let seen = transcript_seen_by_provider(&client, &gateway, &provider, &session_id).await;
        assert_eq!(seen.matches("first question-sentinel").count(), 1, "provider saw:\n{seen}");
        assert_eq!(seen.matches("first answer-sentinel").count(), 1, "provider saw:\n{seen}");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn idempotency_key_retry_during_generation_waits_without_duplicating_history() {
        let home = TempDir::new().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let provider = Provider::start_gated(Arc::clone(&release)).await;
        let gateway = launch(home.path(), &provider).await;
        let client = http();
        let url = format!("{}/v1/chat/completions", gateway.http_url());
        let send = {
            let client = client.clone();
            let url = url.clone();
            let token = gateway.token().to_owned();
            move || {
                let client = client.clone();
                let url = url.clone();
                let token = token.clone();
                async move {
                    client
                        .post(&url)
                        .bearer_auth(token)
                        .header("Idempotency-Key", "retry-during-key")
                        .json(&idempotent_payload())
                        .send()
                        .await
                        .unwrap()
                }
            }
        };

        let first = tokio::spawn(send());
        wait_for_provider_requests(&provider, 1).await;
        let retry = tokio::spawn(send());
        // While the first turn is still generating, the retry must wait for
        // the same receipt rather than seeding again or failing busy.
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(!retry.is_finished(), "retry settled before the first turn");
        assert_eq!(provider.requests.load(Ordering::Relaxed), 1);

        release.store(true, Ordering::Relaxed);
        let first = first.await.unwrap();
        assert_eq!(first.status(), reqwest::StatusCode::OK);
        let session_id = first
            .headers()
            .get("x-hermes-session-id")
            .and_then(|value| value.to_str().ok())
            .unwrap()
            .to_owned();
        let retry = retry.await.unwrap();
        assert_eq!(retry.status(), reqwest::StatusCode::OK);
        assert_eq!(provider.requests.load(Ordering::Relaxed), 1);

        let seen = transcript_seen_by_provider(&client, &gateway, &provider, &session_id).await;
        assert_eq!(seen.matches("first question-sentinel").count(), 1, "provider saw:\n{seen}");
        assert_eq!(seen.matches("first answer-sentinel").count(), 1, "provider saw:\n{seen}");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn idempotency_key_changed_history_fails_without_mutating_the_transcript() {
        let home = TempDir::new().unwrap();
        let provider = Provider::start().await;
        let gateway = launch(home.path(), &provider).await;
        let client = http();
        let url = format!("{}/v1/chat/completions", gateway.http_url());

        let first = client
            .post(&url)
            .bearer_auth(gateway.token())
            .header("Idempotency-Key", "changed-history-key")
            .json(&idempotent_payload())
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), reqwest::StatusCode::OK);
        let session_id = first
            .headers()
            .get("x-hermes-session-id")
            .and_then(|value| value.to_str().ok())
            .unwrap()
            .to_owned();
        let _: Value = first.json().await.unwrap();
        let calls_after_first = provider.requests.load(Ordering::Relaxed);

        // Same key, same final prompt, different seeded history: the key is
        // bound to the complete request, so this fails before any seeding,
        // admission, or provider call can mutate the transcript.
        let changed = client
            .post(&url)
            .bearer_auth(gateway.token())
            .header("Idempotency-Key", "changed-history-key")
            .json(&json!({
                "model": MODEL,
                "messages": [
                    {"role": "user", "content": "changed question-sentinel"},
                    {"role": "assistant", "content": "changed answer-sentinel"},
                    {"role": "user", "content": "second question"},
                ],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(changed.status(), reqwest::StatusCode::CONFLICT);
        let body: Value = changed.json().await.unwrap();
        assert_openai_error(&body, "invalid_request_error");
        assert_eq!(body["error"]["code"], "admission_conflict");
        assert_eq!(provider.requests.load(Ordering::Relaxed), calls_after_first);

        let seen = transcript_seen_by_provider(&client, &gateway, &provider, &session_id).await;
        assert_eq!(seen.matches("first question-sentinel").count(), 1, "provider saw:\n{seen}");
        assert_eq!(seen.matches("first answer-sentinel").count(), 1, "provider saw:\n{seen}");
        assert!(!seen.contains("changed question-sentinel"), "provider saw:\n{seen}");
        assert!(!seen.contains("changed answer-sentinel"), "provider saw:\n{seen}");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn default_profile_has_no_inbound_adapter() {
        let home = TempDir::new().unwrap();
        let provider = Provider::start().await;
        let gateway = Gateway::start(GatewayConfig::new(home.path(), provider.config())).await.unwrap();
        let client = http();
        for request in [
            client.get(format!("{}/v1/models",gateway.http_url())),
            client.post(format!("{}/v1/chat/completions",gateway.http_url())),
        ] {
            assert_eq!(request.bearer_auth(gateway.token()).send().await.unwrap().status(),reqwest::StatusCode::NOT_FOUND);
        }
        assert!(client.get(format!("{}/api/status",gateway.http_url())).bearer_auth(gateway.token()).send().await.unwrap().status().is_success());
        gateway.shutdown().await.unwrap();
    }
}
