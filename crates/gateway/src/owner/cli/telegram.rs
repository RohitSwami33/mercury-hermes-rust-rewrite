use super::{default_dir, discover, existing_dir};
use crate::client::{ClientOptions, GatewayClient};
use anyhow::{Context, Result, anyhow, bail, ensure};
use mercury_telegram::{Settings, Store, Token, parse_allowlist};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

const HELP: &str = "mercury-gateway gateway telegram configure [--data-dir PATH] --bot-token-file PATH --allow-id ID [--allow-id ID ...] [--tools --operator-id ID ... | --cpa-operator-id ID ...]
mercury-gateway gateway telegram status [--data-dir PATH]
mercury-gateway gateway telegram resolve-delivery [--data-dir PATH] --bot-id ID --update-id ID --attempt N --resolution delivered|discard
mercury-gateway gateway telegram resolve-execution [--data-dir PATH] --bot-id ID --update-id ID";

fn print_help() {
    let title = super::Language::detect().select("Headless Telegram for a native profile", "为本地配置管理无界面 Telegram", "為本機設定檔管理無介面 Telegram");
    println!("{title}\n\n{HELP}");
}

pub(super) async fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let command = args.next().unwrap_or_else(|| "--help".to_owned());
    if matches!(command.as_str(), "--help" | "-h") {
        print_help();
        return Ok(());
    }
    ensure!(
        matches!(
            command.as_str(),
            "configure" | "status" | "resolve-delivery" | "resolve-execution"
        ),
        "Unknown Telegram command. Use --help"
    );
    let mut root = None;
    let mut token_path = None;
    let mut allowed = Vec::new();
    let mut cpa_operators = Vec::new();
    let mut operators = Vec::new();
    let mut tools = false;
    let mut bot = None;
    let mut update = None;
    let mut attempt = None;
    let mut resolution = None;
    while let Some(option) = args.next() {
        if matches!(option.as_str(), "--help" | "-h") {
            print_help();
            return Ok(());
        }
        if command == "configure" && option == "--tools" {
            tools = true;
            continue;
        }
        let value = args
            .next()
            .with_context(|| format!("{option} requires a value"))?;
        match (command.as_str(), option.as_str()) {
            (_, "--data-dir") => root = Some(PathBuf::from(value)),
            ("configure", "--bot-token-file") => token_path = Some(PathBuf::from(value)),
            ("configure", "--allow-id") => allowed.push(value),
            ("configure", "--cpa-operator-id") => cpa_operators.push(value),
            ("configure", "--operator-id") => operators.push(value),
            ("resolve-delivery" | "resolve-execution", "--bot-id") => {
                bot = Some(value.parse::<i64>().context("Invalid bot ID")?)
            }
            ("resolve-delivery" | "resolve-execution", "--update-id") => {
                update = Some(value.parse::<i64>().context("Invalid update ID")?)
            }
            ("resolve-delivery", "--attempt") => {
                attempt = Some(value.parse::<i64>().context("Invalid attempt")?)
            }
            ("resolve-delivery", "--resolution") => resolution = Some(value),
            _ => bail!("Unknown option for {command}: {option}"),
        }
    }
    let root = match root {
        Some(root) => root,
        None if command == "configure" && !tools => default_dir().await?,
        None => existing_dir()?,
    };
    if command == "configure" {
        let path = token_path.context("--bot-token-file is required")?;
        let token = credential(&path)?;
        let allowed = parse_allowlist(&allowed)?;
        if tools {
            ensure!(cpa_operators.is_empty(), "Use the text-only Telegram mode to configure CPA operators");
            ensure!(!operators.is_empty(), "--tools requires at least one --operator-id to answer approvals");
            let result = configure_native(&root, token, allowed, parse_allowlist(&operators)?).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            return Ok(());
        }
        ensure!(operators.is_empty(), "--operator-id requires --tools");
        let cpa_operators = if cpa_operators.is_empty() { Default::default() } else { parse_allowlist(&cpa_operators)? };
        fs::create_dir_all(&root).context("Could not create the profile data directory")?;
        let root = fs::canonicalize(&root)?;
        let _owner = super::super::try_profile_lock(&root)?
            .context("Stop the profile gateway before configuring Telegram")?;
        let store = Store::new(&root);
        let bot = store
            .load_settings()
            .map_err(anyhow::Error::msg)?
            .filter(|saved| saved.token.as_ref() == Some(&token))
            .and_then(|saved| saved.bot);
        store
            .save_settings(&Settings {
                version: 1,
                token: Some(token),
                allowed,
                bot,
                enabled: true,
                agent_replies: true,
                cpa_operators,
            })
            .map_err(anyhow::Error::msg)?;
        println!("{}", json!({"enabled":true,"agent_replies":true}));
        return Ok(());
    }

    let client = profile_client(&root).await?;
    let result =
        match command.as_str() {
            "status" => client.request("telegram.status", json!({})).await?,
            "resolve-delivery" => {
                let bot = bot
                    .filter(|id| *id > 0)
                    .context("--bot-id must be positive")?;
                let update = update
                    .filter(|id| *id >= 0)
                    .context("--update-id must be nonnegative")?;
                let attempt = attempt
                    .filter(|n| *n > 0)
                    .context("--attempt must be positive")?;
                let resolution = resolution
                    .filter(|action| matches!(action.as_str(), "delivered" | "discard"))
                    .context("--resolution must be delivered or discard")?;
                client.request("telegram.resolve_delivery", json!({
                "bot_id":bot,"update_id":update,"attempt":attempt,"resolution":resolution,
            })).await?
            }
            "resolve-execution" => {
                let bot = bot
                    .filter(|id| *id > 0)
                    .context("--bot-id must be positive")?;
                let update = update
                    .filter(|id| *id >= 0)
                    .context("--update-id must be nonnegative")?;
                resolve_execution(&client, bot, update).await?
            }
            _ => unreachable!("validated Telegram command"),
        };
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

async fn profile_client(root: &Path) -> Result<GatewayClient> {
    let root = fs::canonicalize(root).context("Could not open the profile data directory")?;
    let owner = discover(&root).await?.context("Start the local profile gateway first")?;
    ensure!(owner.is_native(), "Headless Telegram requires the native profile gateway");
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await?;
    Ok(client)
}

fn native_settings(bot_id: i64, allowed: BTreeSet<i64>, operators: BTreeSet<i64>) -> Result<Value> {
    ensure!(!allowed.is_empty() && allowed.iter().all(|id| *id > 0), "Enter at least one positive Telegram user ID for tool access");
    ensure!(!operators.is_empty() && operators.is_subset(&allowed), "Every Telegram approval operator needs a matching --allow-id");
    let users: BTreeSet<_> = allowed.iter().map(i64::to_string).collect();
    let operators: BTreeSet<_> = operators.iter().map(i64::to_string).collect();
    Ok(json!({
        "bot_id": bot_id, "intake":{"mode":"polling"},
        "access":{"users":users,"operators":operators,"direct_tools":true}
    }))
}

async fn configure_native(root: &Path, token: Token, allowed: BTreeSet<i64>, operators: BTreeSet<i64>) -> Result<Value> {
    let bot_id = token.bot_id().context("Invalid Telegram bot ID")?;
    let settings = native_settings(bot_id, allowed, operators)?;
    let root = fs::canonicalize(root).context("Could not open the profile data directory")?;
    ensure!(!Store::new(&root).has_native_state(bot_id).map_err(anyhow::Error::msg)?,
        "This bot has legacy polling state. Use a separate bot to enable tools and keep its saved deliveries available");

    let client = profile_client(&root).await?;
    let name = format!("telegram-tools-{bot_id}");
    let inventory = client.request("messaging.profile.telegram.list", json!({})).await?;
    let connections = inventory["connections"].as_array().context("Invalid Telegram connection list")?;
    if let Some(connection) = connections.iter()
        .find(|connection| connection["name"] == name || connection["settings"]["bot_id"] == bot_id)
    {
        ensure!(connection["name"] == name
            && connection["settings"]["bot_id"] == bot_id
            && connection["settings"]["intake"]["mode"] == "polling"
            && connection["settings"]["access"]["users"] == settings["access"]["users"]
            && connection["settings"]["access"]["operators"] == settings["access"]["operators"]
            && connection["settings"]["access"]["direct_tools"] == true,
            "This bot already has a native Telegram connection. Edit it in the private profile client");
    } else {
        client.request("messaging.profile.telegram.create", json!({"name":name,"settings":settings})).await?;
    }

    let lease = client.request("messaging.profile.enrollment_begin", json!({"name":name})).await?;
    let id = lease["id"].as_str().context("Invalid Telegram enrollment lease")?;
    client.request("messaging.profile.enrollment_complete", json!({"name":name,"lease":id,"credential":token})).await?;
    client.request("messaging.profile.enable", json!({"name":name,"enabled":true})).await?;
    Ok(json!({"name":name,"enabled":true,"agent_replies":true,"tools":true}))
}

#[cfg(test)]
#[test]
fn native_telegram_enables_tools_only_for_allowlisted_users() {
    let settings = native_settings(42, BTreeSet::from([13, 73]), BTreeSet::from([73])).unwrap();
    assert_eq!(settings, json!({
        "bot_id":42,"intake":{"mode":"polling"},
        "access":{"users":["13","73"],"operators":["73"],"direct_tools":true}
    }));
    assert!(native_settings(42, BTreeSet::from([-100]), BTreeSet::from([-100])).is_err());
    assert!(native_settings(42, BTreeSet::from([13]), BTreeSet::from([73])).is_err());
    assert!(native_settings(42, BTreeSet::from([13]), BTreeSet::new()).is_err());
}

async fn resolve_execution(client: &GatewayClient, bot: i64, update: i64) -> Result<Value> {
    let status = client.request("telegram.status", json!({})).await?;
    ensure!(
        status["bot"]["id"] == bot,
        "Bot ID does not match the saved connection"
    );
    let issue = status["work"]["issues"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|issue| issue["update_id"] == update && issue["stage"] == "turn_unknown")
        .context("No uncertain Telegram execution matches this update")?;
    let session = issue["session_id"]
        .as_str()
        .context("Telegram conversation is unavailable")?;
    let admission = issue["admission_id"]
        .as_str()
        .context("Telegram admission is unavailable")?;
    let generation = issue["execution_generation"]
        .as_u64()
        .context("Telegram admission is unavailable")?;
    client
        .request(
            "session.resume",
            json!({"session_id":session,"omit_messages":true}),
        )
        .await?;
    client
        .request(
            "prompt.resolve_unknown",
            json!({
                "session_id":session,"admission_id":admission,"execution_generation":generation,
            }),
        )
        .await?;
    Ok(json!({"resolved": true, "update_id": update}))
}

fn credential(path: &Path) -> Result<Token> {
    let meta =
        fs::symlink_metadata(path).context("Could not inspect the Telegram bot token file")?;
    ensure!(
        meta.is_file() && !meta.file_type().is_symlink(),
        "Telegram bot token file must be a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "Make the Telegram bot token file private with chmod 600"
        );
    }
    let limit = 1024;
    let mut value = String::new();
    File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut value)
        .context("Could not read the Telegram bot token file")?;
    if value.len() as u64 > limit {
        return Err(anyhow!("Telegram bot token file is too large"));
    }
    Ok(Token::parse(&value)?)
}
