use super::Language;
use super::operator::Target;
use crate::{
    client::GatewayClient,
    native_commands::{Action, Parsed, Scope, parse},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::io::{self, IsTerminal, Read, Write};

pub(super) fn help(language: Language) -> String {
    [
        language.select("Inspect or manage a running Mercury profile", "查看或管理运行中的 Mercury 配置", "檢視或管理執行中的 Mercury 設定檔"),
        "\n\n",
        language.select("Usage: ", "用法：", "用法："),
        "mercury-gateway [gateway] admin [CONNECTION OPTIONS] COMMAND\n\n",
        language.select("Connection options:", "连接选项：", "連線選項："),
        "\n  [--data-dir PATH] [--profile NAME]            ",
        language.select("Discover the running local owner (default)", "查找本地运行中的网关（默认）", "尋找本機執行中的閘道（預設）"),
        "\n  --url URL [--token-file PATH] [--tls-ca PATH]  ",
        language.select("Connect to a configured gateway", "连接到指定的网关", "連線至指定的閘道"),
        "\n  ",
        language.select(
            "MERCURY_GATEWAY_URL selects a configured gateway unless --url, --profile,\n  or --data-dir is given.",
            "未指定 --url、--profile 或 --data-dir 时，使用 MERCURY_GATEWAY_URL 选择网关。",
            "未指定 --url、--profile 或 --data-dir 時，使用 MERCURY_GATEWAY_URL 選擇閘道。",
        ),
        "\n\n",
        language.select("Commands:", "命令：", "命令："),
        "\n  commands [--params JSON]               ",
        language.select("List commands from the owner's registry", "列出网关注册的命令", "列出閘道註冊的命令"),
        "\n  resolve NAME [--params JSON]           ",
        language.select("Look up a registered command or alias", "查询已注册的命令或别名", "查詢已註冊的命令或別名"),
        "\n  complete [PREFIX] [--params JSON]      ",
        language.select("Complete a command name", "补全命令名称", "補全命令名稱"),
        "\n  command TEXT [--params JSON]           ",
        language.select(
            "Run a registered command (quote TEXT if it has spaces)",
            "执行已注册的命令（TEXT 包含空格时请加引号）",
            "執行已註冊的命令（TEXT 包含空格時請加引號）",
        ),
        "\n  settings show                          ",
        language.select("Show profile configuration", "显示当前配置", "顯示目前的設定檔"),
        "\n  settings memory get                    ",
        language.select("List memory providers and the selected provider", "列出记忆提供商及当前选择", "列出記憶供應商及目前選項"),
        "\n  settings memory set --params JSON      ",
        language.select("Select a memory provider (provider)", "选择记忆提供商（provider）", "選擇記憶供應商（provider）"),
        "\n  settings memory notes --stdin          ",
        language.select("Read one private note request from redirected JSON", "从重定向的 JSON 输入读取一项私有笔记请求", "從重新導向的 JSON 輸入讀取一項私人筆記請求"),
        "\n  settings provider get                  ",
        language.select("Show active model provider settings", "显示当前模型提供商设置", "顯示目前模型供應商的設定"),
        "\n  settings provider set --params JSON    ",
        language.select("Replace active model provider settings", "替换当前模型提供商设置", "取代目前模型供應商的設定"),
        "\n  settings credentials status            ",
        language.select("Show the profile's credential storage policy", "显示当前配置的凭据存储策略", "顯示目前設定檔的憑證儲存原則"),
        "\n  settings credentials save SLUG --key-stdin\n                                         ",
        language.select("Save a provider key from redirected input (local owner)", "从重定向的标准输入保存提供商密钥（本地网关）", "從重新導向的標準輸入儲存供應商金鑰（本機閘道）"),
        "\n  settings credentials disconnect SLUG   ",
        language.select("Clear a saved provider key (local owner)", "清除已保存的提供商密钥（本地网关）", "清除已儲存的供應商金鑰（本機閘道）"),
        "\n  profiles list                          ",
        language.select("List profiles visible to the owner connection", "列出当前连接可见的配置", "列出目前連線可見的設定檔"),
        "\n  profiles describe [--params JSON]      ",
        language.select("Describe the current profile or a named profile (name)", "查看当前配置或指定配置（name）", "檢視目前或指定的設定檔（name）"),
        "\n  profiles create --params JSON          ",
        language.select("Create a profile (name, optional soul)", "新建配置（name，可选 soul）", "建立設定檔（name，可選 soul）"),
        "\n  sessions list [--params JSON]          ",
        language.select(
            "List stored sessions (e.g. archive, query, limit)",
            "列出已保存的会话（如 archive、query、limit）",
            "列出已儲存的工作階段（如 archive、query、limit）",
        ),
        "\n  sessions get --params JSON             ",
        language.select("Inspect one session (session_id)", "查看会话（session_id）", "檢視工作階段（session_id）"),
        "\n  sessions set --params JSON             ",
        language.select(
            "Change catalog flags (session_id, pinned and/or archived)",
            "修改会话标记（session_id、pinned 和/或 archived）",
            "修改工作階段標記（session_id、pinned 和/或 archived）",
        ),
        "\n  sessions archive --params JSON         ",
        language.select("Archive a session (session_id)", "归档会话（session_id）", "封存工作階段（session_id）"),
        "\n  sessions restore --params JSON         ",
        language.select("Restore an archived session (session_id)", "恢复已归档的会话（session_id）", "還原已封存的工作階段（session_id）"),
        "\n  routines list [--params JSON]          ",
        language.select("List scheduled routines", "列出定时任务", "列出排程工作"),
        "\n  routines create --params JSON          ",
        language.select(
            "Create a routine (prompt, schedule, optional name)",
            "创建定时任务（prompt、schedule，可选 name）",
            "建立排程工作（prompt、schedule，可選 name）",
        ),
        "\n  routines pause|resume|remove|run --params JSON",
        "\n                                         ",
        language.select("Operate on a routine by ID or name (name)", "按 ID 或名称操作定时任务（name）", "依 ID 或名稱操作排程工作（name）"),
        "\n  inbox list [--params JSON]             ",
        language.select(
            "List scheduled Inbox deliveries (optional limit, offset)",
            "列出定时任务投递到收件箱的内容（可选 limit、offset）",
            "列出排程工作傳送至收件匣的內容（可選 limit、offset）",
        ),
        "\n  inbox read --params JSON               ",
        language.select(
            "Mark an Inbox item read or unread (id or session_id, optional read)",
            "标记为已读或未读（id 或 session_id，可选 read）",
            "標記為已讀或未讀（id 或 session_id，可選 read）",
        ),
        "\n\n",
        language.select(
            "--params takes one JSON object after the command. The gateway validates the\nparameters and permissions. Successful calls print the owner's JSON result.",
            "在命令后通过 --params 传入一个 JSON 对象。网关验证参数和权限，调用成功后输出 JSON 结果。",
            "在命令後透過 --params 傳入一個 JSON 物件。閘道驗證參數與權限，呼叫成功後輸出 JSON 結果。",
        ),
    ].concat()
}

pub(super) async fn run(target: Target, args: Vec<String>) -> Result<()> {
    if args.is_empty() || (args.len() == 1 && matches!(args[0].as_str(), "-h" | "--help")) {
        println!("{}", help(Language::detect()));
        return Ok(());
    }
    let (method, params) = if args == ["settings", "memory", "notes", "--stdin"] {
        let input = io::stdin();
        ("memory.notes", read_note(&target, input.lock(), input.is_terminal())?)
    } else {
        prepare_request(&target, &args, || {
            let input = io::stdin();
            read_key(input.lock(), input.is_terminal())
        })?
    };
    let client = target.connect().await?;
    let mut attach_on_refusal = None;
    if let Some(session_id) = params["session_id"].as_str() {
        match method {
            "commands.catalog" | "command.resolve" | "command.complete" | "complete.slash" => {
                attach_session(&client, session_id, &params).await?;
            }
            "slash.exec" => match params["command"].as_str().map(parse) {
                Some(Parsed::Builtin { definition, .. }) if definition.action == Action::Help => {
                    if let Err(attach_error) = attach_session(&client, session_id, &params).await {
                        // Read-only help can check native admission after a failed attachment.
                        // Detached help success or a filtered-out command cannot resolve it.
                        if let Err(error) = client.request(method, params).await
                            && error.reason().is_some_and(|reason| reason != "unknown_command")
                        {
                            return Err(error).with_context(|| format!("{method} failed"));
                        }
                        return Err(attach_error);
                    }
                }
                Some(Parsed::Builtin { definition, .. })
                    if matches!(definition.scope, Scope::Chat | Scope::LocalChat) =>
                {
                    attach_on_refusal = Some(session_id);
                }
                Some(Parsed::Plugin { .. }) => attach_on_refusal = Some(session_id),
                _ => {}
            },
            _ => {}
        }
    }
    let result = if let Some(session_id) = attach_on_refusal {
        // Let the server check admission before resuming on the same socket.
        let initial = client.request(method, params.clone()).await;
        if matches!(&initial, Err(error) if error.reason() == Some("not_attached")) {
            attach_session(&client, session_id, &params).await?;
            client.request(method, params).await
        } else {
            initial
        }
    } else {
        client.request(method, params).await
    }
        .with_context(|| format!("{method} failed"))?;
    drop(client);

    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &result).context("Writing admin result")?;
    writeln!(stdout).context("Writing admin result")
}

async fn attach_session(client: &GatewayClient, session_id: &str, params: &Value) -> Result<()> {
    let mut resume = json!({"session_id": session_id, "omit_messages": true});
    // Preserve native profile and grant validation without forwarding resume options.
    for key in ["profile", "profile_id"] {
        if let Some(value) = params.get(key) {
            resume[key] = value.clone();
        }
    }
    if let Some(reference) = params.get("ref") {
        resume["ref"] = json!({
            "profile_id": reference["profile_id"],
            "session_id": reference["session_id"],
        });
    }
    client
        .request("session.resume", resume)
        .await
        .context("session.resume failed")?;
    Ok(())
}

// A configured gateway URL can come from the ambient environment. Only a
// discovered local owner may receive redirected keys or clear a saved key.
fn prepare_request(
    target: &Target,
    args: &[String],
    input: impl FnOnce() -> Result<String>,
) -> Result<(&'static str, Value)> {
    let action = match args {
        [group, item, action @ ..] if group == "settings" && item == "credentials" => action,
        _ => return request(args),
    };
    if matches!(action, [verb] if verb == "status") {
        return Ok(("setup.status", json!({})));
    }
    ensure!(
        matches!(target, Target::Local { .. }),
        "Select a local profile with --data-dir or --profile to change provider credentials"
    );
    match action {
        [verb, slug, source] if verb == "save" && source == "--key-stdin" => {
            let key = input()?;
            Ok(("model.save_key", json!({"slug":slug, "api_key":key})))
        }
        [verb, slug] if verb == "disconnect" => Ok(("model.disconnect", json!({"slug":slug}))),
        _ => bail!("Use settings credentials status, save SLUG --key-stdin or disconnect SLUG"),
    }
}

fn read_note(target: &Target, input: impl Read, terminal: bool) -> Result<Value> {
    ensure!(matches!(target, Target::Local { .. }), "Select a local profile for private notes");
    ensure!(!terminal, "Redirect one JSON note request to standard input");
    let mut bytes = Vec::new();
    input.take(65_537).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65_536, "The note request exceeds 64 KiB");
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("Expected one JSON note request"))?;
    ensure!(value.is_object(), "The note request must be a JSON object");
    Ok(value)
}

fn read_key(input: impl Read, terminal: bool) -> Result<String> {
    ensure!(!terminal, "Redirect one provider key to standard input");
    // Allow the model.save_key limit plus CRLF and one byte to detect overflow.
    let mut raw = String::new();
    input.take(4099).read_to_string(&mut raw)
        .map_err(|_| anyhow::anyhow!("Could not read a UTF-8 provider key"))?;
    let key = raw.strip_suffix("\r\n").or_else(|| raw.strip_suffix('\n')).unwrap_or(&raw);
    ensure!(
        !key.trim().is_empty() && key.len() <= 4096 && !key.chars().any(char::is_control),
        "Supply a single provider key of 1 to 4096 UTF-8 bytes"
    );
    Ok(key.to_owned())
}

fn request(args: &[String]) -> Result<(&'static str, Value)> {
    let end = args
        .iter()
        .position(|arg| arg == "--params")
        .unwrap_or(args.len());
    let (words, options) = args.split_at(end);
    if let Some(option) = words.iter().find(|arg| arg.starts_with('-')) {
        let flag = option.split('=').next().unwrap_or(option);
        bail!("Unknown admin option {flag}. Use admin --help");
    }
    let mut params: Map<String, Value> = match options {
        [] => Map::new(),
        [_, raw] => serde_json::from_str(raw).context("--params requires a JSON object")?,
        _ => bail!("Expected one --params JSON object after the admin command"),
    };

    use ParamUse::{Forbidden, Optional, Required};
    let mut words = words.iter().map(String::as_str);
    let (method, param_use) = match (words.next(), words.next(), words.next(), words.next()) {
        (Some("commands"), None, None, None) => ("commands.catalog", Optional),
        (Some("resolve"), Some(name), None, None) if !name.trim().is_empty() => {
            set_operand(&mut params, "name", name)?;
            ("command.resolve", Optional)
        }
        (Some("complete"), prefix, None, None) => {
            set_operand(&mut params, "prefix", prefix.unwrap_or_default())?;
            ("command.complete", Optional)
        }
        (Some("command"), Some(text), None, None) if !text.trim().is_empty() => {
            set_operand(&mut params, "command", text)?;
            ("slash.exec", Optional)
        }
        (Some("settings"), Some("show"), None, None) => {
            params.insert("command".into(), Value::from("/config"));
            ("slash.exec", Forbidden)
        }
        (Some("settings"), Some("memory"), Some("get"), None) => ("memory.providers", Forbidden),
        (Some("settings"), Some("memory"), Some("set"), None) => ("memory.provider.set", Required),
        (Some("settings"), Some("provider"), Some("get"), None) => ("provider.get", Forbidden),
        (Some("settings"), Some("provider"), Some("set"), None) => ("provider.set", Required),
        (Some("profiles"), Some("list"), None, None) => ("profiles.list", Forbidden),
        (Some("profiles"), Some("describe"), None, None) => ("profiles.describe", Optional),
        (Some("profiles"), Some("create"), None, None) => ("profiles.create", Required),
        (Some("sessions"), Some("list"), None, None) => {
            let scope = params.entry("scope").or_insert(Value::Null);
            if scope.is_null() {
                *scope = Value::from("stored");
            }
            ("session.list", Optional)
        }
        (Some("sessions"), Some("get"), None, None) => ("session.info", Required),
        (Some("sessions"), Some("set"), None, None) => ("catalog.session.set", Required),
        (Some("sessions"), Some(action @ ("archive" | "restore")), None, None) => {
            set_operand(&mut params, "archived", action == "archive")?;
            ("catalog.session.set", Required)
        }
        (
            Some("routines"),
            Some(action @ ("list" | "create" | "pause" | "resume" | "remove" | "run")),
            None,
            None,
        ) => {
            set_operand(&mut params, "action", action)?;
            ("cron.manage", if action == "list" { Optional } else { Required })
        }
        (Some("inbox"), Some("list"), None, None) => ("inbox.list", Optional),
        (Some("inbox"), Some("read"), None, None) => ("inbox.read", Required),
        _ => bail!("Unknown or incomplete admin command. Use admin --help"),
    };
    match param_use {
        Required => ensure!(!options.is_empty(), "This admin command requires --params JSON"),
        Forbidden => ensure!(options.is_empty(), "This admin command does not take --params"),
        Optional => {}
    }
    Ok((method, Value::Object(params)))
}

enum ParamUse {
    Forbidden,
    Optional,
    Required,
}

// Positional operands and the command itself are explicit; JSON cannot silently override them.
fn set_operand(params: &mut Map<String, Value>, key: &str, value: impl Into<Value>) -> Result<()> {
    ensure!(!params.contains_key(key), "--params may not override {key}");
    params.insert(key.to_owned(), value.into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Language, Target, help, prepare_request, read_key, request};

    #[test]
    fn notes_require_a_local_owner_and_a_bounded_json_object() {
        let remote = Target::Remote { url: "https://example.invalid".into(), token_file: None, tls_ca: None };
        let local = Target::Local { data_dir: None, profile: None };
        let input = br#"{"action":"list","target":"memory"}"#;
        assert!(super::read_note(&remote, &input[..], false).is_err());
        assert!(super::read_note(&local, &input[..], true).is_err());
        assert!(super::read_note(&local, &b"[]"[..], false).is_err());
        assert!(super::read_note(&local, &b"{}{}"[..], false).is_err());
        let mut data = input.to_vec();
        data.resize(65_536, b' ');
        let note = super::read_note(&local, &data[..], false).unwrap();
        assert_eq!(note["action"], "list");
        data.push(b' ');
        assert!(super::read_note(&local, &data[..], false).is_err());
        for locale in [Language::English, Language::Simplified, Language::Traditional] {
            assert!(help(locale).contains("settings memory notes --stdin"));
        }
    }

    #[test]
    fn credential_help_explains_redirected_input_in_each_language() {
        for (language, words) in [
            (Language::English, "redirected input"),
            (Language::Simplified, "重定向的标准输入"),
            (Language::Traditional, "重新導向的標準輸入"),
        ] {
            let text = help(language);
            assert!(text.contains("settings credentials status"));
            assert!(text.contains("settings credentials save SLUG --key-stdin"));
            assert!(text.contains(words));
            assert!(text.contains("settings credentials disconnect SLUG"));
        }
    }

    #[test]
    fn redirected_key_is_one_bounded_line_and_errors_never_quote_the_input() {
        assert!(read_key(b"key".as_slice(), true).is_err());
        for ending in ["", "\n", "\r\n"] {
            let exact = "k".repeat(4096);
            let input = format!("{exact}{ending}");
            assert_eq!(read_key(input.as_bytes(), false).unwrap(), exact);
        }
        for bad in [b"" as &[u8], b"  \n", b"marker\nnext", b"marker\n\n", b"marker\0", b"marker\xff"] {
            let error = read_key(bad, false).unwrap_err();
            assert!(!format!("{error:#}").contains("marker"));
        }
        assert!(read_key("k".repeat(4097).as_bytes(), false).is_err());
        let mut excessive = std::io::Cursor::new(vec![b'x'; 8192]);
        assert!(read_key(&mut excessive, false).is_err());
        assert_eq!(excessive.position(), 4099);
    }

    #[test]
    fn credential_mutations_require_a_local_owner_and_explicit_input() {
        let remote = Target::Remote { url: "https://example.invalid".into(), token_file: None, tls_ca: None };
        let local = Target::Local { data_dir: None, profile: None };
        let request = |target, words: &[&str]| {
            let mut args = vec!["settings".into(), "credentials".into()];
            args.extend(words.iter().map(|word| (*word).to_owned()));
            prepare_request(target, &args, || panic!("unexpected read of standard input"))
        };
        let args = ["settings", "credentials", "save", "active", "--key-stdin"].map(String::from);
        let save = prepare_request(&local, &args, || Ok("key-fixture".into())).unwrap();
        assert_eq!(save, ("model.save_key", serde_json::json!({"slug":"active", "api_key":"key-fixture"})));
        let get = ["settings", "provider", "get"].map(String::from);
        assert_eq!(prepare_request(&local, &get, || unreachable!()).unwrap().0, "provider.get");
        let other = ["sessions", "credentials", "status"].map(String::from);
        assert!(prepare_request(&local, &other, || unreachable!()).is_err());
        assert_eq!(request(&remote, &["status"]).unwrap(), ("setup.status", serde_json::json!({})));
        for args in [&["save", "active", "--key-stdin"][..], &["disconnect", "active"]] {
            let error = request(&remote, args).unwrap_err();
            assert!(error.to_string().contains("local profile"));
        }
        for args in [
            &["save", "active", "marker"][..],
            &["save", "active"],
            &["disconnect", "active", "--key-stdin"],
            &["save", "active", "--key-stdin", "--params", "{}"],
            &["status", "--params", "{}"],
        ] {
            let error = request(&local, args).unwrap_err();
            assert!(error.to_string().starts_with("Use settings credentials"));
            assert!(!error.to_string().contains("marker"));
        }
        assert_eq!(
            request(&local, &["disconnect", "my-endpoint"]).unwrap(),
            ("model.disconnect", serde_json::json!({"slug": "my-endpoint"}))
        );
    }

    #[test]
    fn inbox_admin_commands_map_to_canonical_rpc_methods() {
        let (method, params) = request(&["inbox".into(), "list".into()]).unwrap();
        assert_eq!(method, "inbox.list");
        assert_eq!(params, serde_json::json!({}));

        let (method, params) = request(&[
            "inbox".into(),
            "read".into(),
            "--params".into(),
            r#"{"id":"run-1","read":true}"#.into(),
        ])
        .unwrap();
        assert_eq!(method, "inbox.read");
        assert_eq!(params, serde_json::json!({"id":"run-1","read":true}));
        assert!(request(&["inbox".into(), "read".into()]).is_err());
    }
}
