//! Headless gateway client: mint a native WebSocket ticket with a deployment
//! token and issue one JSON-RPC call. This is the same transport the desktop
//! uses in Settings › Gateways › Remote.

use super::Language;
use crate::client::{ClientOptions, GatewayClient, TlsCertificate};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use mercury_engine::environment::nonempty;
use std::{fs, io::{IsTerminal, Write}, path::{Path, PathBuf}, time::Duration};

pub(super) fn help(language: Language) -> String {
    [
        language.select("Mercury gateway client", "Mercury 网关客户端", "Mercury 閘道用戶端"),
        "\n\n",
        language.select("Usage: ", "用法：", "用法："),
        "mercury-gateway client --url URL [OPTIONS]\n\n",
        language.select("Options:", "选项：", "選項："),
        "\n  --url URL                ",
        language.select(
            "Gateway origin, for example https://gateway.example.com",
            "网关地址，例如 https://gateway.example.com",
            "閘道位址，例如 https://gateway.example.com",
        ),
        "\n  --token TOKEN            ",
        language.select("Deployment or session token", "部署令牌或会话令牌", "部署權杖或工作階段權杖"),
        "\n  --token-file PATH        ",
        language.select("Read the token from a file", "从文件读取令牌", "從檔案讀取權杖"),
        "\n  --tls-ca PATH            ",
        language.select("Additional PEM root certificate for a private gateway CA", "私有网关 CA 的额外 PEM 根证书", "私有閘道 CA 的額外 PEM 根憑證"),
        "\n  --accept-cert            ",
        language.select("Accept the gateway certificate without prompting", "不经提示直接接受网关证书", "不經提示直接接受閘道憑證"),
        "\n  --method NAME            ",
        language.select(
            "JSON-RPC method to call (default: rpc.discover)",
            "调用的 JSON-RPC 方法（默认 rpc.discover）",
            "呼叫的 JSON-RPC 方法（預設 rpc.discover）",
        ),
        "\n  --params JSON            ",
        language.select("JSON object of method parameters (default: {})", "方法参数的 JSON 对象（默认 {}）", "方法參數的 JSON 物件（預設 {}）"),
        "\n  --timeout SECONDS        ",
        language.select("Request timeout (default: 120)", "请求超时秒数（默认 120）", "請求逾時秒數（預設 120）"),
        "\n  -h, --help               ",
        language.select("Show this help", "显示此帮助", "顯示此說明"),
        "\n\n",
        language.select(
            "The token defaults to $MERCURY_DASHBOARD_SESSION_TOKEN, then $MERCURY_GATEWAY_TOKEN.\nThe gateway URL defaults to $MERCURY_GATEWAY_URL.",
            "令牌默认取自 $MERCURY_DASHBOARD_SESSION_TOKEN，其次是 $MERCURY_GATEWAY_TOKEN。\n网关地址默认取自 $MERCURY_GATEWAY_URL。",
            "權杖預設取自 $MERCURY_DASHBOARD_SESSION_TOKEN，其次是 $MERCURY_GATEWAY_TOKEN。\n閘道位址預設取自 $MERCURY_GATEWAY_URL。",
        ),
    ].concat()
}

pub(super) fn resolve_token(token: Option<String>, token_file: Option<&Path>) -> Result<String> {
    let token = match (token, token_file) {
        (Some(_), Some(_)) => bail!("Use --token or --token-file, not both"),
        (Some(token), None) => token,
        (None, Some(path)) => fs::read_to_string(path)
            .with_context(|| format!("Could not read gateway token file {}", path.display()))?,
        (None, None) => match nonempty("MERCURY_DASHBOARD_SESSION_TOKEN")? {
            Some(token) => Some(token),
            None => nonempty("MERCURY_GATEWAY_TOKEN")?,
        }
            .context("Supply --token-file or set MERCURY_DASHBOARD_SESSION_TOKEN or MERCURY_GATEWAY_TOKEN")?,
    };
    ensure!(!token.trim().is_empty(), "The gateway token must not be empty");
    Ok(token)
}

pub(super) async fn run(args: impl IntoIterator<Item = String>) -> Result<()> {
    let mut url = None;
    let mut token = None;
    let mut token_file = None;
    let mut tls_ca = None;
    let mut accept_cert = false;
    let mut method = "rpc.discover".to_owned();
    let mut params = json!({});
    let mut timeout = 120;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--url" | "--gateway" => {
                url = Some(args.next().context("--url requires a gateway URL")?)
            }
            "--token" => token = Some(args.next().context("--token requires a token")?),
            "--token-file" => {
                token_file = Some(PathBuf::from(
                    args.next().context("--token-file requires a path")?,
                ))
            }
            "--tls-ca" => tls_ca = Some(PathBuf::from(args.next().context("--tls-ca requires a path")?)),
            "--accept-cert" => accept_cert = true,
            "--method" => method = args.next().context("--method requires a name")?,
            "--params" => {
                let raw = args.next().context("--params requires JSON")?;
                params = serde_json::from_str(&raw).context("--params must be a JSON object")?;
                ensure!(params.is_object(), "--params must be a JSON object");
            }
            "--timeout" => {
                timeout = args
                    .next()
                    .context("--timeout requires seconds")?
                    .parse::<u64>()
                    .context("--timeout must be whole seconds")?;
                ensure!(
                    (1..=3600).contains(&timeout),
                    "--timeout must be between 1 and 3600 seconds"
                );
            }
            "--help" | "-h" => {
                println!("{}", help(Language::detect()));
                return Ok(());
            }
            _ => bail!("Unknown option: {arg}. Use --help"),
        }
    }
    if url.is_none() { url = nonempty("MERCURY_GATEWAY_URL")?; }
    let url = url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .context("--url or MERCURY_GATEWAY_URL is required")?
        .trim_end_matches('/')
        .to_owned();
    let token = resolve_token(token, token_file.as_deref())?;

    let tls_pin = if url.starts_with("https://") && tls_ca.is_none() {
        let TlsCertificate { fingerprint, der, .. } = crate::client::probe_tls(&url)
            .await
            .context("Could not read the gateway certificate")?;
        println!("Gateway presented certificate SHA-256 {fingerprint}");
        if !accept_cert {
            ensure!(
                std::io::stdin().is_terminal(),
                "This certificate is not trusted yet. Run interactively, or pass --accept-cert or --tls-ca"
            );
            print!("Accept this certificate? [y/N] ");
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            ensure!(
                matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
                "Gateway certificate was not accepted"
            );
        }
        Some(der)
    } else {
        None
    };
    let client = GatewayClient::new(ClientOptions {
        request_timeout: Duration::from_secs(timeout),
        tls_ca,
        tls_pin,
        ..ClientOptions::default()
    });
    client
        .connect_remote(&url, token.trim())
        .await
        .context("Could not connect to the gateway")?;
    let response: Value = client
        .request(&method, params)
        .await
        .with_context(|| format!("{method} failed"))?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    client.close();
    Ok(())
}
