//! Each saved machine's own version, for Settings › About.
//!
//! Mercury updates itself and cannot update a gateway running on another machine, so About names
//! this app's build first and then lets every saved gateway speak for itself: each row carries the
//! version that machine reported, or "Version unknown", which is never read as up to date.
//!
//! A gateway is asked over a socket it already holds open (`rpc.discover`). Reading About never
//! dials one, so a machine that is asleep, offline or not connected is left unknown instead of
//! being woken to answer. An answer belongs to where its row led when the question went out: an
//! edited or removed row drops the old answer, and a slower probe never overwrites a newer one.
use super::{Mercury, Message, connections::{self, Mode}, remote, ui, updates};
use crate::appearance::text;
use crate::i18n::{tr, tr_format};
use crate::gateway_registry::Gateway;
use iced::{
    Alignment, Element, Fill, Task,
    widget::{button, column, row},
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

/// How long an open socket gets to name its own version before its row reads unknown.
const ANSWER: Duration = Duration::from_secs(8);
/// The longest version a machine may name: a release tag and its build suffix.
const MAX_VERSION: usize = 64;

/// What a row says about its machine's version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Version {
    /// Asked of a machine that had a socket open; it has not answered yet.
    Asking,
    /// No answer: the machine is asleep, offline or refused, or it named nothing usable. A failed
    /// check is never treated as up to date.
    Unknown,
    /// The version that machine reported.
    Known(String),
}

#[derive(Default)]
pub(super) struct State {
    /// Each saved row's last answer, by gateway id.
    versions: HashMap<String, Version>,
    /// Where each stored answer came from: an answer for the address a row led to before an edit
    /// is not that row's answer.
    targets: HashMap<String, String>,
    /// The newest probe of each row, so a slower answer is not published over a newer one.
    probes: HashMap<String, u64>,
}

#[derive(Clone, Debug)]
pub(super) enum Action {
    /// Ask every saved gateway that already holds a socket open. Never dials one.
    Refresh,
    /// The answer to one probe: its gateway id, ordinal, where the row led, and what it named.
    Answered { id: String, probe: u64, target: String, result: Result<String, ()> },
}

/// One line of the About list: a machine, the version it reported and the note beside it.
pub(super) struct Reading {
    pub label: String,
    pub target: String,
    pub version: String,
    pub note: String,
    /// This row is the app and the runtime it started, not a gateway on another machine.
    pub app: bool,
    /// The machine this window's chat is attached to.
    pub window: bool,
}

/// Where a saved row leads. An answer belongs to the address it came from, so a row whose URL, SSH
/// target or profile was edited after the probe started is never handed that answer.
fn leads_to(row: &Gateway) -> String {
    let ssh = &row.ssh;
    format!(
        "{:?}|{}|{}|{}|{}|{}|{}",
        row.mode,
        row.url.trim().trim_end_matches('/'),
        ssh.host.trim(),
        ssh.user.trim(),
        ssh.port.trim(),
        ssh.agent_path.trim(),
        ssh.profile.trim()
    )
}

/// The version a gateway names in its own handshake, and nothing the desktop inferred from its own
/// build. `rpc.discover` carries `version` for both dialects; anything else is no answer.
fn reported(reply: &Value) -> Option<String> {
    let found = reply["version"].as_str()?.trim();
    (!found.is_empty() && found.len() <= MAX_VERSION && found.bytes().all(|b| b.is_ascii_graphic()))
        .then(|| found.to_owned())
}

impl State {
    /// Start a probe: from now on a newer probe owns the row. A row that already carries an answer
    /// for where it leads keeps it on screen while the question is repeated.
    fn begin(&mut self, id: &str, target: &str) -> u64 {
        let probe = self.probes.get(id).map_or(1, |last| last.wrapping_add(1));
        self.probes.insert(id.to_owned(), probe);
        let current = self.targets.get(id).is_some_and(|known| known == target);
        if !current || !self.versions.contains_key(id) {
            self.versions.insert(id.to_owned(), Version::Asking);
        }
        // The row reads as checking from the moment the question goes out, while a late reply or
        // a row that moved still cannot claim an answer it does not own.
        self.targets.insert(id.to_owned(), target.to_owned());
        probe
    }

    /// Store an answer, or mark the row unknown when the machine named no version. `leads` is where
    /// the row leads now, or `None` when it was removed: an answer for a row that moved, or for a
    /// probe a newer one replaced, is dropped.
    fn adopt(&mut self, id: &str, probe: u64, target: &str, leads: Option<&str>, result: Result<String, ()>) {
        if leads != Some(target) || self.probes.get(id) != Some(&probe) {
            return;
        }
        self.targets.insert(id.to_owned(), target.to_owned());
        let version = match result {
            Ok(found) => Version::Known(found),
            Err(()) => Version::Unknown,
        };
        self.versions.insert(id.to_owned(), version);
    }

    /// The answer for a row, only while it was asked of where the row leads now.
    fn version(&self, row: &Gateway) -> Option<&Version> {
        let target = self.targets.get(&row.id)?;
        (*target == leads_to(row)).then(|| self.versions.get(&row.id)).flatten()
    }

    /// A removed row's answer, and its probe, go with it.
    fn forget(&mut self, rows: &[Gateway]) {
        let kept: HashSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        self.versions.retain(|id, _| kept.contains(id.as_str()));
        self.targets.retain(|id, _| kept.contains(id.as_str()));
        self.probes.retain(|id, _| kept.contains(id.as_str()));
    }
}

/// One tunnel exists at a time, so only the SSH row whose mode and exact SSH configuration the
/// live connection selection names owns it (`connections::row_connected`). A sibling row never
/// borrows the tunnel's origin, and therefore never its socket or its version.
fn ssh_tunnel_origin(live: &connections::Config, tunnel: Option<&str>, row: &Gateway) -> Option<String> {
    let url = tunnel?;
    (row.mode == Mode::Ssh && live.mode == Mode::Ssh && live.ssh == row.ssh)
        .then(|| url.trim().trim_end_matches('/').to_owned())
}

/// Where a row's gateway is reachable if this window already has it open. A row with no open
/// origin holds no socket, so asking it can be left alone instead of dialing a sleeping machine.
fn open_origin(app: &Mercury, row: &Gateway) -> Option<String> {
    match row.mode {
        Mode::Local => None,
        Mode::Remote | Mode::Cloud => Some(row.url.trim().trim_end_matches('/').to_owned()),
        Mode::Ssh => ssh_tunnel_origin(
            &app.connections.config,
            app.connections.tunnel.as_ref().map(|tunnel| tunnel.url.as_str()),
            row,
        ),
    }
}

/// A socket the row already holds open, if it holds one. Nothing here dials: asking a machine that
/// is asleep would wake it only to be told its version.
fn socket(app: &Mercury, row: &Gateway) -> Option<Arc<remote::Connection>> {
    let origin = open_origin(app, row)?;
    let active = app.chat.connection();
    app.gateway_pool
        .values()
        .chain(active.iter())
        .filter(|socket| socket.is_open())
        .find(|socket| {
            socket.route.auth_origin().is_some_and(|found| found.trim_end_matches('/') == origin)
        })
        .cloned()
}

/// A gateway names its own version in `rpc.discover`. A machine that refuses, names nothing usable
/// or does not answer in time has not answered.
async fn question(socket: Arc<remote::Connection>) -> Result<String, ()> {
    let reply = tokio::time::timeout(ANSWER, socket.ask_open("rpc.discover", serde_json::json!({})))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    reported(&reply).ok_or(())
}

/// Ask each saved gateway that already holds a socket for the version it runs. A row with no socket
/// is left unknown, so reading About cannot wake a machine.
fn ask(app: &mut Mercury) -> Task<Message> {
    let rows: Vec<Gateway> = app
        .connections
        .config
        .registry
        .gateways
        .iter()
        .filter(|row| !matches!(row.mode, Mode::Local))
        .cloned()
        .collect();
    app.machine_versions.forget(&rows);
    let mut asked = Vec::new();
    for row in rows {
        let Some(socket) = socket(app, &row) else { continue };
        let target = leads_to(&row);
        let probe = app.machine_versions.begin(&row.id, &target);
        let (id, led) = (row.id.clone(), target.clone());
        asked.push(Task::perform(question(socket), move |result| {
            Message::MachineVersions(Action::Answered { id: id.clone(), probe, target: led.clone(), result })
        }));
    }
    if asked.is_empty() {
        return Task::none();
    }
    Task::batch(asked)
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    match action {
        Action::Refresh => ask(app),
        Action::Answered { id, probe, target, result } => {
            let leads = app.connections.config.registry.get(&id).map(leads_to);
            app.machine_versions.adopt(&id, probe, &target, leads.as_deref(), result);
            Task::none()
        }
    }
}

/// The saved row this window's chat is attached to, if any. `None` is this app's own runtime.
fn attached(app: &Mercury) -> Option<&str> {
    let socket = app.chat.connection();
    let origin = socket.as_ref()?.route.auth_origin()?.trim().trim_end_matches('/').to_owned();
    let live = &app.connections.config;
    let tunnel = app.connections.tunnel.as_ref().map(|tunnel| tunnel.url.as_str());
    app.connections
        .config
        .registry
        .gateways
        .iter()
        .find(|row| match row.mode {
            Mode::Local => false,
            // An SSH chat runs on the tunnel's URL: the row the live selection's tunnel belongs
            // to is the machine the window is on, checked the same way `open_origin` does.
            Mode::Ssh => ssh_tunnel_origin(live, tunnel, row).is_some_and(|held| held == origin),
            Mode::Remote | Mode::Cloud => row.url.trim().trim_end_matches('/') == origin.as_str(),
        })
        .map(|row| row.id.as_str())
}

/// This app's own row. A saved Local gateway is the same machine — the local runtime is this app's
/// own executable — so its label names this row instead of the machine appearing twice.
fn app_reading(app: &Mercury, local: Option<&Gateway>, window: bool) -> Reading {
    let version = format!("v{}", updates::current());
    let state = &app.updates;
    let note = match &state.update {
        Some(update) => tr_format!(
            "Update available (v{} → v{})",
            "有可用更新（v{} → v{}）",
            "有可用更新（v{} → v{}）",
            updates::current(),
            update.version
        ),
        // Only a check that finished cleanly may call this build current.
        None if state.checked && !state.busy => tr("Up to date").to_owned(),
        None => String::new(),
    };
    Reading {
        label: local.map_or_else(|| tr("This app").to_owned(), |row| row.label.clone()),
        target: local.map_or_else(|| tr("This computer").to_owned(), Gateway::target),
        version,
        note,
        app: true,
        window,
    }
}

fn machine_reading(app: &Mercury, row: &Gateway) -> Reading {
    let (version, note) = match app.machine_versions.version(row) {
        Some(Version::Known(found)) => (format!("v{found}"), String::new()),
        Some(Version::Asking) => (tr("Checking…").to_owned(), String::new()),
        Some(Version::Unknown) => (
            tr("Version unknown").to_owned(),
            tr("The gateway did not answer within 8 seconds.").to_owned(),
        ),
        None => (tr("Version unknown").to_owned(), tr("Not connected.").to_owned()),
    };
    Reading {
        label: row.label.clone(),
        target: row.target(),
        version,
        note,
        app: false,
        window: attached(app) == Some(row.id.as_str()),
    }
}

/// Every saved machine once: this app's build, then one row per gateway, in the order the person
/// saved them.
pub(super) fn readings(app: &Mercury) -> Vec<Reading> {
    let gateways = &app.connections.config.registry.gateways;
    let local = gateways.iter().find(|row| matches!(row.mode, Mode::Local));
    let mut readings = vec![app_reading(app, local, attached(app).is_none())];
    readings.extend(
        gateways
            .iter()
            .filter(|row| !matches!(row.mode, Mode::Local))
            .map(|row| machine_reading(app, row)),
    );
    readings
}

pub(super) fn view(app: &Mercury) -> Element<'static, Message> {
    let p = ui::palette(app.dark);
    let mut body = column![].spacing(10);
    for reading in readings(app) {
        let mut label = row![text(reading.label).size(13)].spacing(6).align_y(Alignment::Center);
        if reading.app {
            label = label.push(text(tr("This app")).size(11).color(p.muted));
        }
        if reading.window {
            label = label.push(text(tr("This window")).size(11).color(p.muted));
        }
        let mut right = column![text(reading.version).size(12)].spacing(2).align_x(Alignment::End);
        if !reading.note.is_empty() {
            right = right.push(text(reading.note).size(11).color(p.muted));
        }
        body = body.push(
            row![
                column![label, text(reading.target).size(11).color(p.muted)].spacing(2).width(Fill),
                right,
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        );
    }
    body = body.push(
        row![
            text(tr("Mercury asks a gateway for its version only while it is already connected, so a machine that is asleep or offline reads unknown. Only this app updates itself from here."))
                .size(11)
                .color(p.muted)
                .width(Fill),
            button(text(tr("Check again")).size(11))
                .style(ui::quiet_button)
                .padding([4, 8])
                .on_press(Message::MachineVersions(Action::Refresh)),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    );
    body.into()
}

#[cfg(test)]
mod tests;
