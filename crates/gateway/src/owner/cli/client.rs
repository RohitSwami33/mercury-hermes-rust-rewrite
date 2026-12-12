//! Headless gateway client: mint a native WebSocket ticket with a deployment
//! token and issue one JSON-RPC call. This is the same transport the desktop
//! uses in Settings › Gateways › Remote.

use crate::client::{ClientOptions, GatewayClient, TlsCertificate};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use mercury_engine::environment::nonempty;
use std::{fs, io::{IsTerminal, Write}, path::{Path, PathBuf}, time::Duration};

const USAGE: &str = "Mercury gateway client

Usage: mercury-gateway client --url URL [OPTIONS]

Options:
  --url URL                Gateway origin, for example https://gateway.example.com
  --token TOKEN            Deployment or session token
  --token-file PATH        Read the token from a file
  --tls-ca PATH            Additional PEM root certificate for a private gateway CA
  --accept-cert            Accept the gateway certificate without prompting
  --method NAME            JSON-RPC method to call (default: rpc.discover)
  --params JSON            JSON object of method parameters (default: {})
  --timeout SECONDS        Request timeout (default: 120)
  -h, --help               Show this help

The token defaults to $MERCURY_DASHBOARD_SESSION_TOKEN, then $MERCURY_GATEWAY_TOKEN.
The gateway URL defaults to $MERCURY_GATEWAY_URL.";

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
                println!("{USAGE}");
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
