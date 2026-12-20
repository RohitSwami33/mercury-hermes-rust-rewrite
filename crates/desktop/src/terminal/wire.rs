//! A native viewer of Mercury's authenticated /api/host-terminal socket.
use crate::i18n::tr;
use super::{Action, Bookmark, Scope};
use mercury_engine::Config;
use iced::futures::{SinkExt, StreamExt, channel::mpsc::Sender};
use serde::Deserialize;
use std::{path::PathBuf, time::Duration};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_tls_with_config, tungstenite::Message};

#[derive(Clone)]
pub(super) enum Access {
    Local {
        root: PathBuf,
        provider: Config,
    },
    Remote {
        root: PathBuf,
        url: String,
        auth_origin: String,
        token: String,
        /// The profile whose home the host should start the session in.
        profile: Option<String>,
        tls_ca: Option<PathBuf>,
        tls_pin: Option<Vec<u8>>,
    },
}

/// What a terminal socket asks the host for. The profile has to ride here: the host resolves the
/// session's home directory from this parameter, so a sibling profile would otherwise open the
/// server default home.
#[derive(Default)]
pub(super) struct SocketQuery<'a> {
    pub ticket: &'a str,
    pub attach: Option<&'a str>,
    pub launch_key: Option<uuid::Uuid>,
    pub cwd: Option<&'a std::path::Path>,
    pub cols: u16,
    pub rows: u16,
    pub close: bool,
    pub profile: Option<&'a str>,
}

/// The launch key a terminal request carries: a local, unattached session launches from its
/// bookmark, and anything else names a terminal instead.
fn launch_key(attach: Option<&str>, local: bool, bookmark: &std::path::Path) -> Result<Option<uuid::Uuid>, String> {
    if attach.is_some() || !local {
        return Ok(None);
    }
    let key = bookmark
        .file_stem()
        .and_then(|value| value.to_str())
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
        .ok_or(tr("Invalid terminal launch key"))?;
    Ok(Some(key))
}

/// The ticketed socket URL for one terminal request.
pub(super) fn terminal_url(mut url: url::Url, query: &SocketQuery<'_>) -> url::Url {
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("ticket", query.ticket);
        if let Some(id) = query.attach {
            pairs.append_pair("attach", id);
        } else {
            if let Some(key) = query.launch_key {
                pairs.append_pair("launch_key", &key.to_string());
            }
            if let Some(cwd) = query.cwd {
                pairs.append_pair("cwd", &cwd.to_string_lossy());
            }
        }
        pairs.append_pair("cols", &query.cols.to_string());
        pairs.append_pair("rows", &query.rows.to_string());
        if query.close {
            pairs.append_pair("action", "close");
        }
        if let Some(profile) = query.profile {
            pairs.append_pair("profile", profile);
        }
    }
    url
}

const EXPIRED: &str = "Terminal exited or expired";
const WAIT: Duration = Duration::from_secs(15);
const META: &str = "\0HERMES_TERMINAL_META:";
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    terminal_id: Option<String>,
    #[serde(default)]
    shell: String,
    #[serde(default)]
    closed: bool,
}

pub(super) enum Command {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    End,
}

fn origin(value: &str) -> Result<url::Url, String> {
    let base = url::Url::parse(value).map_err(|_| tr("Invalid terminal gateway address"))?;
    let loopback = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(base.scheme() == "https" || (base.scheme() == "http" && loopback))
        || base.host().is_none()
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(tr("Use HTTPS or a local loopback gateway for the terminal.").into());
    }
    Ok(base)
}

impl Access {
    async fn ticket(&self) -> Result<(url::Url, String), String> {
        match self {
            Self::Local { root, provider } => {
                let owner = mercury_gateway::owner::ensure_local(root, provider)
                    .await
                    .map_err(|e| crate::tr_format!("Could not reach the profile gateway: {e}", "无法连接配置的网关：{e}", "無法連線設定檔的閘道：{e}"))?;
                let (http, ticket) = owner.terminal_ticket().await.map_err(|e| e.to_string())?;
                Ok((origin(&http)?, ticket))
            }
            Self::Remote { root, url, auth_origin, token, profile: _, tls_ca, tls_pin } => {
                let base = origin(url)?;
                let mut endpoint = base.clone();
                endpoint.set_path(&format!(
                    "{}/api/webapp/socket-ticket",
                    base.path().trim_end_matches('/')
                ));
                endpoint
                    .query_pairs_mut()
                    .append_pair("socket", "host-terminal");
                let token = if token.is_empty() {
                    crate::gateway_oauth::access_token(root, auth_origin).await?
                } else {
                    token.clone()
                };
                let mut builder = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(WAIT);
                if let Some(pin) = tls_pin.as_deref() {
                    builder = builder.use_preconfigured_tls(
                        mercury_gateway::client::tls_client_config(None, Some(pin))
                            .map_err(|_| tr("Could not configure terminal TLS"))?,
                    );
                } else if let Some(ca) = tls_ca {
                    let pem = std::fs::read(ca).map_err(|e| crate::tr_format!("Could not read the CA certificate: {e}", "无法读取 CA 证书：{e}", "無法讀取 CA 憑證：{e}"))?;
                    for cert in reqwest::Certificate::from_pem_bundle(&pem)
                        .map_err(|_| tr("Could not parse the CA certificate").to_owned())?
                    {
                        builder = builder.add_root_certificate(cert);
                    }
                }
                let client = builder.build()
                    .map_err(|_| tr("Could not initialize terminal authentication"))?;
                let response = client
                    .post(endpoint)
                    .header("X-Hermes-Session-Token", token)
                    .send()
                    .await
                    .map_err(|_| tr("Terminal ticket service unavailable"))?;
                if !response.status().is_success() {
                    return Err(crate::tr_format!("Terminal ticket refused ({})", "终端票据被拒绝（{}）", "終端機票據被拒絕（{}）", response.status()));
                }
                #[derive(Deserialize)]
                struct Ticket {
                    ticket: String,
                }
                let reply = response
                    .json::<Ticket>()
                    .await
                    .map_err(|_| tr("Invalid terminal ticket response"))?;
                if reply.ticket.is_empty() {
                    return Err(tr("The terminal ticket is empty").into());
                }
                Ok((base, reply.ticket))
            }
        }
    }
}

pub(super) struct Request {
    pub access: Access,
    pub scope: Scope,
    pub bookmark: PathBuf,
    pub attach: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

impl Request {
    async fn open(&self, close: bool) -> Result<(Socket, Metadata), String> {
        let (mut url, ticket) = self.access.ticket().await?;
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .map_err(|_| tr("Invalid terminal transport"))?;
        url.set_path(&format!(
            "{}/api/host-terminal",
            url.path().trim_end_matches('/')
        ));
        let launch_key = launch_key(
            self.attach.as_deref(),
            matches!(self.access, Access::Local { .. }),
            &self.bookmark,
        )?;
        let profile = match &self.access {
            Access::Local { .. } => None,
            Access::Remote { profile, .. } => profile.as_deref(),
        };
        let url = terminal_url(url, &SocketQuery {
            ticket: &ticket,
            attach: self.attach.as_deref(),
            launch_key,
            cwd: self.scope.workspace.as_deref(),
            cols: self.cols,
            rows: self.rows,
            close,
            profile,
        });
        let (tls_ca, tls_pin) = match &self.access {
            Access::Local { .. } => (None, None),
            Access::Remote { tls_ca, tls_pin, .. } => (tls_ca.as_deref(), tls_pin.as_deref()),
        };
        let connector = mercury_gateway::client::tls_connector(tls_ca, tls_pin)
            .map_err(|_| tr("Could not configure terminal TLS"))?;
        // Errors from the WebSocket library can contain the ticketed URL.
        let (mut socket, _) = tokio::time::timeout(
            WAIT,
            connect_async_tls_with_config(url.as_str(), None, false, connector),
        )
        .await
        .map_err(|_| tr("Terminal connection timed out"))?
        .map_err(|_| tr("Terminal socket unavailable"))?;
        let metadata = tokio::time::timeout(WAIT, async {
            while let Some(frame) = socket.next().await {
                match frame.map_err(|_| tr("Terminal connection lost during attach"))? {
                    Message::Text(text) => {
                        return serde_json::from_str::<Metadata>(
                            text.strip_prefix(META).ok_or(tr("Terminal metadata missing"))?,
                        )
                        .map_err(|_| tr("Invalid terminal metadata").to_owned());
                    }
                    Message::Ping(_) | Message::Pong(_) => continue,
                    Message::Close(frame) => return Err(close_reason(frame.as_ref())),
                    _ => return Err(tr("Unexpected data before terminal metadata").into()),
                }
            }
            Err(tr("Terminal disconnected before attachment").into())
        })
        .await
        .map_err(|_| tr("Timed out waiting for terminal metadata"))??;
        Ok((socket, metadata))
    }

    pub async fn end(&self) -> Result<(), String> {
        if self.attach.is_none() && !matches!(self.access, Access::Local { .. }) {
            return Err(tr("Missing terminal ID").into());
        }
        match self.open(true).await {
            Ok((mut socket, response)) => {
                let _ = socket.close(None).await;
                if !response.closed {
                    return Err(tr("Gateway did not confirm terminal close").into());
                }
            }
            Err(e) if e == EXPIRED => {}
            Err(e) => return Err(e),
        }
        match std::fs::remove_file(&self.bookmark) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(crate::tr_format!(
                "Terminal ended, but its bookmark could not be removed: {e}", "终端已结束，但无法移除书签：{e}", "終端機已結束，但無法移除書籤：{e}"
            )),
        }
    }

    pub async fn stream(
        mut self,
        tab: u64,
        generation: u64,
        input: async_channel::Receiver<Command>,
        mut ui: Sender<Action>,
    ) {
        let result = self.pump(tab, generation, input, &mut ui).await;
        let expired = result.as_ref().is_err_and(|reason| reason == EXPIRED);
        let reason = result.err().map(display_reason);
        let _ = ui
            .send(Action::Disconnected(tab, generation, reason, expired))
            .await;
    }

    async fn pump(
        &mut self,
        tab: u64,
        gen_id: u64,
        input: async_channel::Receiver<Command>,
        ui: &mut Sender<Action>,
    ) -> Result<(), String> {
        if input.is_closed() {
            return Ok(());
        }
        let (mut socket, metadata) = self.open(false).await?;
        let id = metadata
            .terminal_id
            .filter(|id| !id.is_empty() && id.len() <= 512)
            .ok_or(tr("Terminal ID missing from gateway reply"))?;
        if self.attach.as_ref().is_some_and(|expected| *expected != id) {
            return Err(tr("Gateway returned a different terminal").into());
        }
        let created = self.attach.is_none();
        self.attach = Some(id.clone());
        if created {
            let record = Bookmark {
                scope: self.scope.clone(),
                terminal_id: Some(id.clone()),
                name: metadata.shell.clone(),
            };
            let path = self.bookmark.clone();
            let saved = tokio::task::spawn_blocking(move || record.save(&path))
                .await
                .map_err(|e| e.to_string())?;
            if let Err(e) = saved {
                let cleanup = self.end().await;
                return Err(match cleanup {
                    Ok(()) => crate::tr_format!("Could not save terminal for reattachment: {e}", "无法保存终端以供重新连接：{e}", "無法儲存終端機以供重新連線：{e}"),
                    Err(error) => {
                        crate::tr_format!("Could not save terminal or confirm its closure: {e}; {error}", "无法保存终端或确认其已关闭：{e}；{error}", "無法儲存終端機或確認其已關閉：{e}；{error}")
                    }
                });
            }
        }
        if ui
            .send(Action::Attached(tab, gen_id, id, metadata.shell))
            .await
            .is_err()
        {
            return Ok(());
        }
        loop {
            tokio::select! {
                command = input.recv() => match command {
                    Ok(Command::Input(bytes)) => socket.send(Message::Binary(bytes.into())).await
                        .map_err(|_| tr("Could not send terminal input"))?,
                    Ok(Command::Resize { cols, rows }) => socket.send(Message::Text(
                        format!("\x1b[RESIZE:{cols};{rows}]").into())).await.map_err(|_| tr("Could not resize terminal"))?,
                    Ok(Command::End) => {
                        self.end().await?;
                        let _ = ui.send(Action::Closed(tab, gen_id, Ok(()))).await;
                        break;
                    }
                    Err(_) => break,
                },
                frame = socket.next() => match frame {
                    Some(Ok(Message::Binary(data))) => {
                        if ui.send(Action::Output(tab, gen_id, data.to_vec().into())).await.is_err() { break; }
                    }
                    Some(Ok(Message::Close(frame))) => return Err(close_reason(frame.as_ref())),
                    Some(Ok(Message::Ping(_))) => socket.flush().await.map_err(|_| tr("Terminal disconnected"))?,
                    Some(Ok(_)) => {},
                    Some(Err(_)) | None => return Err(tr("Terminal connection lost").into()),
                }
            }
        }
        let _ = socket.close(None).await;
        Ok(())
    }
}

// Keep the canonical expiry reason until end() has finished bookmark cleanup.
fn display_reason(error: String) -> String {
    if error == EXPIRED { tr(EXPIRED).to_owned() } else { error }
}

fn close_reason(frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame>) -> String {
    match frame.map(|f| u16::from(f.code)) {
        Some(4410) => EXPIRED.into(),
        Some(4409) => tr("Terminal attached in another window").into(),
        Some(4401 | 4403) => tr("Terminal access denied").into(),
        _ => tr("Terminal detached").into(),
    }
}

#[cfg(test)]
mod tests {
    use super::origin;

    #[tokio::test]
    async fn failed_attach_disconnects_the_requested_tab_and_generation() {
        use super::{Access, Action, Request, Scope};
        use crate::i18n::{Language, activate};
        use iced::futures::{StreamExt, channel::mpsc};

        let request = Request {
            access: Access::Remote {
                root: Default::default(), url: "invalid".into(), auth_origin: String::new(),
                token: String::new(), profile: None, tls_ca: None, tls_pin: None,
            },
            scope: Scope { route: "remote".into(), workspace: None },
            bookmark: Default::default(), attach: Some("A1B2".into()), cols: 80, rows: 24,
        };
        let (_commands, input) = async_channel::bounded(1);
        let (ui, mut events) = mpsc::channel(1);
        activate(Some(Language::Traditional));
        request.stream(7, 42, input, ui).await;
        activate(None);
        assert!(matches!(events.next().await,
            Some(Action::Disconnected(7, 42, Some(reason), false)) if reason == "終端機閘道地址無效"));
        assert!(events.next().await.is_none());
    }

    #[test]
    fn expiry_is_localized_only_for_display() {
        use crate::i18n::{Language, activate};
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;
        let frame = CloseFrame { code: 4410.into(), reason: "".into() };
        for (language, message) in [
            (Language::Simplified, "终端已退出或过期"),
            (Language::Traditional, "終端機已退出或過期"),
        ] {
            activate(Some(language));
            let reason = super::close_reason(Some(&frame));
            assert_eq!(reason, super::EXPIRED);
            assert_eq!(super::display_reason(reason), message);
            assert_eq!(super::display_reason("Error 41".into()), "Error 41");
        }
    }

    #[test]
    fn remote_plain_http_is_refused() {
        assert!(origin("http://gateway.lan:6969").is_err());
        assert!(origin("http://127.0.0.1:6969").is_ok());
        assert!(origin("https://mercury.example.com").is_ok());
        assert!(origin("ws://gateway.lan:6969").is_err());
    }
}

#[cfg(test)]
#[test]
fn only_a_local_unattached_session_reads_its_bookmark() {
    let id = uuid::Uuid::new_v4();
    let bookmark = std::path::PathBuf::from(format!("{}.json", id));
    assert_eq!(launch_key(None, true, &bookmark).unwrap(), Some(id), "a new local session launches from it");
    assert_eq!(launch_key(Some("A1B2"), true, &bookmark).unwrap(), None, "an attach names the terminal");
    assert_eq!(launch_key(None, false, &bookmark).unwrap(), None, "a remote session has no local bookmark");
    assert_eq!(launch_key(Some("A1B2"), false, &bookmark).unwrap(), None);
    let broken = std::path::PathBuf::from("not-a-key.json");
    assert!(launch_key(None, true, &broken).is_err(), "a local bookmark that is not a key is a refusal");
}

#[cfg(test)]
#[test]
fn a_named_profile_rides_the_terminal_socket() {
    let base = url::Url::parse("wss://host/api/host-terminal").unwrap();
    let named = terminal_url(base.clone(), &SocketQuery { ticket: "t", profile: Some("worker"), ..Default::default() });
    assert!(named.query().unwrap().contains("profile=worker"), "the host needs the profile to pick the home: {named}");
    let plain = terminal_url(base, &SocketQuery { ticket: "t", profile: None, ..Default::default() });
    assert!(!plain.query().unwrap().contains("profile="), "a default route asks for no profile: {plain}");
}
