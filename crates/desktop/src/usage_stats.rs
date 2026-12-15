//! "Share usage stats?" (discovery/usage-stats-dialog.tsx, usage-stats-copy.ts, store/shared-metrics.ts):
//! an opt-in offered from the notifications tray, explained in "Help improve Mercury", and switched
//! off again in Settings › About. Nothing is sent unless the person chose Share.
//!
//! What is shared is one package a day in the shared-metrics v3 format
//! (hermes_cli/observability/schemas/hermes.shared_metrics.v3.schema.json): a random install ID,
//! the machine's OS family and architecture, the app version, and a single `hermes.client.active`
//! counter for the day. No chats, files, prompts, models or names. The answer and the ID are kept
//! in this agent's data folder, so each agent answers for itself as upstream's profile-scoped one does.
use crate::i18n::tr;
use super::{Mercury, Message, Session};
use crate::appearance::{DISPLAY_FONT, text};
use crate::portal_shell::roles;
use crate::ui::medium;
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use iced::{
    Alignment, Border, Color, Element, Fill, Task,
    widget::{Space, button, column, container, mouse_area, row, stack},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(super) const ENDPOINT: &str = "https://telemetry.nousresearch.com/v1/telemetry";
const DOCS: &str = "https://hermes-agent.nousresearch.com/docs/developer-guide/relay-shared-metrics";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Answer { Shared, Declined }

#[derive(Clone, Debug)]
pub(super) enum Action {
    /// The tray's Review: open "Help improve Mercury".
    Review,
    Close,
    Answer(Answer),
    /// Settings › About's switch.
    Toggle(bool),
    OpenDocs,
    /// The hourly look at whether today's package is due.
    Due,
    Sent(String, NaiveDate, Result<(), String>),
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Saved {
    #[serde(default)]
    pub(super) answer: Option<Answer>,
    #[serde(default)]
    pub(super) install_id: Option<String>,
    #[serde(default)]
    pub(super) package_id: Option<String>,
    #[serde(default)]
    package_time: Option<i64>,
    #[serde(default)]
    /// The UTC day (YYYY-MM-DD) whose package was accepted.
    last_sent: Option<String>,
}

#[derive(Default)]
pub(super) struct State {
    saved: Saved,
    pub(super) dialog: bool,
    sending: bool,
}

pub(super) fn path() -> Option<PathBuf> { Session::default_dir().ok().map(|dir| dir.join("usage-stats.json")) }

fn read_saved(path: &Path) -> Result<Saved, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(error) => Err(error.to_string()),
    }
}

pub(super) fn change_saved<T>(path: &Path, change: impl FnOnce(&mut Saved) -> T) -> Result<(Saved, T), String> {
    let folder = path.parent().ok_or(tr("No settings folder was found."))?;
    std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    let _lock = super::credential_files::lock(path)?;
    let mut saved = read_saved(path)?;
    let previous = saved.clone();
    let result = change(&mut saved);
    if saved != previous {
        let bytes = serde_json::to_vec(&saved).map_err(|error| error.to_string())?;
        super::credential_files::replace(path, &bytes)?;
    }
    Ok((saved, result))
}

/// This profile's saved answer, read by the long-frame collector before it keeps or sends anything.
pub(super) fn shared(path: &Path) -> bool {
    read_saved(path).is_ok_and(|saved| saved.answer == Some(Answer::Shared))
}

/// The install ID both packages carry: one random value per profile data folder, never a new one.
pub(super) fn install_id(path: &Path) -> Result<String, String> {
    let (saved, ()) = change_saved(path, |saved| {
        saved.install_id.get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
    })?;
    saved.install_id.ok_or_else(|| tr("No install ID was saved.").to_owned())
}

impl State {
    pub fn load() -> Self {
        let saved = path().and_then(|path| read_saved(&path).ok()).unwrap_or_default();
        Self { saved, ..Self::default() }
    }
    fn change<T>(&mut self, change: impl FnOnce(&mut Saved) -> T) -> Result<T, String> {
        let path = path().ok_or(tr("No settings folder was found."))?;
        let (saved, result) = change_saved(&path, change)?;
        self.saved = saved;
        Ok(result)
    }
    pub(super) fn sharing(&self) -> bool { self.saved.answer == Some(Answer::Shared) }
    pub(super) fn refresh_consent(&mut self) {
        let Some(saved) = path().and_then(|file| read_saved(&file).ok()) else { return };
        if saved.answer != self.saved.answer {
            self.dialog = false;
        }
        self.saved = saved;
    }
    /// The tray offers the question until it has an answer.
    pub(super) fn unanswered(&self) -> bool { self.saved.answer.is_none() }
}

fn clear_package(saved: &mut Saved) {
    saved.package_id = None;
    saved.package_time = None;
}

fn set_answer(saved: &mut Saved, answer: Answer) {
    saved.answer = Some(answer);
    if answer == Answer::Declined {
        clear_package(saved);
    }
}

fn pending_package(saved: &mut Saved, now: DateTime<Utc>) -> Option<(String, Value)> {
    let today = now.date_naive();
    if saved.answer != Some(Answer::Shared) || saved.last_sent.as_deref() == Some(today.to_string().as_str()) {
        return None;
    }
    let previous = saved.package_time.and_then(|seconds| DateTime::from_timestamp(seconds, 0))
        .filter(|time| time.date_naive() == today)
        .zip(saved.package_id.as_ref());
    let (time, id) = previous.map(|(time, id)| (time, id.clone()))
        .unwrap_or_else(|| (now, uuid::Uuid::new_v4().to_string()));
    saved.package_time = Some(time.timestamp());
    saved.package_id = Some(id.clone());
    let install_id = saved.install_id.get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
    let body = package(install_id, &id, time);
    Some((id, body))
}

fn mark_sent(saved: &mut Saved, id: &str, day: NaiveDate) {
    if saved.package_id.as_deref() == Some(id) {
        saved.last_sent = Some(day.to_string());
        clear_package(saved);
    }
}

/// The architecture `std::env::consts::ARCH` names, as the shared-metrics resource spells it.
fn architecture(arch: &str) -> &'static str {
    match arch { "aarch64" => "arm64", "x86_64" => "x86_64", "x86" => "x86", "arm" => "arm", _ => "unknown" }
}

/// The OS `std::env::consts::OS` names, as the shared-metrics resource spells it.
fn os_family(os: &str) -> &'static str {
    match os { "macos" => "macos", "linux" => "linux", "windows" => "windows", _ => "unknown" }
}

/// The client resource both shared-metrics packages carry; no field identifies the machine.
pub(super) fn resource() -> Value {
    let architecture = architecture(std::env::consts::ARCH);
    let os_family = os_family(std::env::consts::OS);
    json!({ "architecture": architecture, "hermes_version": format!("rust-{}", crate::updates::current()), "install_method": "unknown", "os_family": os_family })
}

/// One day's package in the v3 shape: the window it covers ends now.
pub(super) fn package(install_id: &str, package_id: &str, now: DateTime<Utc>) -> Value {
    let stamp = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Secs, true);
    json!({
        "schema_version": "hermes.shared_metrics.v3",
        "package_id": package_id,
        "install_id": install_id,
        "period_start": stamp(now - Duration::days(1)),
        "period_end": stamp(now),
        "generated_at": stamp(now),
        "resource": resource(),
        "metrics": [{ "name": "hermes.client.active", "type": "counter", "dimensions": {}, "value": 1 }],
    })
}

/// Post one package. Any 2xx is an acceptance; the caller decides what a failure leaves pending.
pub(super) async fn send(url: &str, body: &Value) -> Result<(), String> {
    let response = reqwest::Client::new().post(url).header("User-Agent", "hermes-agent-shared-metrics/1").json(body)
        .timeout(std::time::Duration::from_secs(20)).send().await.map_err(|e| e.to_string())?;
    if response.status().is_success() { Ok(()) } else { Err(format!("HTTP {}", response.status())) }
}

async fn post(path: &Path, id: &str, body: Value, url: &str) -> Result<(), String> {
    let saved = read_saved(path)?;
    if saved.answer != Some(Answer::Shared) || saved.package_id.as_deref() != Some(id) {
        return Err(tr("Usage sharing settings changed before sending.").into());
    }
    send(url, &body).await
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let state = &mut app.usage_stats;
    match action {
        Action::Review => { state.dialog = true; app.tray.open = false; }
        Action::Close => state.dialog = false,
        Action::OpenDocs => if let Err(error) = super::open_url(DOCS) { app.error(error); },
        Action::Answer(answer) => {
            if let Err(error) = state.change(|saved| set_answer(saved, answer)) {
                app.error(error);
                return Task::none();
            }
            state.dialog = false;
            // A fresh answer re-scopes the long-frame collector: Share starts it, No thanks drops it.
            app.usage_frames.reload();
            return update(app, Action::Due);
        }
        Action::Toggle(on) => return update(app, Action::Answer(if on { Answer::Shared } else { Answer::Declined })),
        Action::Due => {
            if state.sending || cfg!(test) { return Task::none(); }
            let now = Utc::now();
            let today = now.date_naive();
            let Some(path) = path() else { return Task::none(); };
            let Ok(Some((id, body))) = state.change(|saved| pending_package(saved, now)) else { return Task::none(); };
            state.sending = true;
            return Task::perform(async move {
                let result = post(&path, &id, body, ENDPOINT).await;
                (id, result)
            }, move |(id, result)| Message::UsageStats(Action::Sent(id, today, result)));
        }
        Action::Sent(id, day, result) => {
            state.sending = false;
            if result.is_ok() {
                let _ = state.change(|saved| mark_sent(saved, &id, day));
            }
        }
    }
    Task::none()
}

/// "Help improve Mercury": what is shared, then Share stats / Not now.
pub(super) fn dialog(app: &Mercury) -> Option<Element<'_, Message>> {
    if !app.usage_stats.dialog { return None; }
    let dark = app.dark;
    let act = Message::UsageStats;
    let brand = crate::shell_art::accent().fill();
    let line = |words: &'static str| text(words).size(14).color(roles::ink(dark, 0.72));
    let share = button(text(tr("Share stats")).size(14).font(medium())).padding([10, 18]).on_press(act(Action::Answer(Answer::Shared)))
        .style(move |_, status| button::Style {
            background: Some(if matches!(status, button::Status::Hovered) { crate::appearance::srgb_mix(brand, Color::WHITE, 0.12) } else { brand }.into()),
            text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() });
    let quiet = |label: &'static str, message: Message| button(text(label).size(14).font(medium())).padding([10, 18]).on_press(message)
        .style(move |_, status| button::Style { background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered) { 0.1 } else { 0.06 }).into()),
            text_color: roles::ink(dark, 0.95), border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() });
    let link = button(text(tr("See what’s shared")).size(14).color(if dark { crate::appearance::srgb_mix(brand, Color::WHITE, 0.45) } else { brand })).padding(0).on_press(act(Action::OpenDocs)).style(|_, _| button::Style::default());
    let body = column![
        text(tr("Help improve Mercury")).size(28).font(DISPLAY_FONT),
        line(tr("Share usage stats so we can find bugs and see what works. Your chats and files are never shared.")),
        line(tr("Sent once a day with a random ID. Turn it off anytime in Settings.")),
        link,
        row![Space::new().width(Fill), quiet(tr("No thanks"), act(Action::Answer(Answer::Declined))), quiet(tr("Not now"), act(Action::Close)), share].spacing(8).align_y(Alignment::Center),
    ].spacing(14);
    let panel = container(body).padding(28).max_width(460).style(move |_| container::Style {
        background: Some(roles::sidebar(dark).into()), border: Border { radius: 8.0.into(), width: 1.0, color: roles::ink(dark, 0.1) }, ..Default::default() });
    let scrim = mouse_area(container(Space::new().width(Fill).height(Fill)).width(Fill).height(Fill)
        .style(|_| container::Style { background: Some(Color { a: 0.45, ..Color::BLACK }.into()), ..Default::default() })).on_press(act(Action::Close));
    Some(stack![scrim, container(mouse_area(panel).on_press(Message::Tray(super::tray::Action::Hold))).center(Fill)].into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focusing_a_window_refreshes_settings_and_closes_an_answered_consent_prompt() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let file = path().unwrap();
            app.usage_stats.dialog = true;
            change_saved(&file, |saved| set_answer(saved, Answer::Shared)).unwrap();
            let _ = app.update(Message::Notification(crate::notifications::Action::Focus(true)));
            assert!(app.usage_stats.sharing());
            assert!(!app.usage_stats.unanswered());
            assert!(!app.usage_stats.dialog);
            change_saved(&file, |saved| set_answer(saved, Answer::Declined)).unwrap();
            let _ = app.update(Message::Notification(crate::notifications::Action::Focus(true)));
            assert!(!app.usage_stats.sharing());
            assert!(!app.usage_stats.unanswered());
        });
    }

    #[test]
    fn a_days_package_carries_only_the_install_the_machine_and_that_it_was_used() {
        let id = uuid::Uuid::new_v4().to_string();
        let package = package(&id, &uuid::Uuid::new_v4().to_string(), Utc::now());
        if let Ok(path) = std::env::var("MERCURY_USAGE_PACKAGE_OUT") { std::fs::write(path, package.to_string()).unwrap(); }
        assert_eq!(package["schema_version"], "hermes.shared_metrics.v3");
        assert_eq!(package["install_id"], id.as_str());
        let keys: Vec<&String> = package.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 8, "{keys:?}");
        assert_eq!(package["metrics"], json!([{ "name": "hermes.client.active", "type": "counter", "dimensions": {}, "value": 1 }]));
        assert!(package["resource"]["hermes_version"].as_str().unwrap().starts_with("rust-"));
    }

    #[test]
    fn an_in_flight_send_preserves_an_opt_out_from_another_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage-stats.json");
        change_saved(&path, |saved| {
            saved.answer = Some(Answer::Shared);
            saved.package_id = Some("previous-package".into());
        }).unwrap();
        change_saved(&path, |saved| set_answer(saved, Answer::Declined)).unwrap();
        let today = Utc::now().date_naive();
        let (saved, ()) = change_saved(&path, |saved| mark_sent(saved, "previous-package", today)).unwrap();
        assert_eq!(saved.answer, Some(Answer::Declined));
        assert!(saved.last_sent.is_none());
        assert!(saved.package_id.is_none());
    }

    #[test]
    fn retries_keep_their_package_on_the_same_day_and_rotate_at_midnight() {
        let before_midnight = "2026-12-02T23:45:00Z".parse::<DateTime<Utc>>().unwrap();
        let after_midnight = before_midnight + Duration::minutes(30);
        let mut saved = Saved { answer: Some(Answer::Shared), ..Default::default() };
        let (first_id, first_body) = pending_package(&mut saved, before_midnight).unwrap();
        assert_eq!(pending_package(&mut saved, before_midnight + Duration::minutes(5)), Some((first_id.clone(), first_body)));

        let (new_id, new_body) = pending_package(&mut saved, after_midnight).unwrap();
        assert_ne!(first_id, new_id);
        assert_eq!(new_body["period_end"], "2026-12-03T00:15:00Z");
        mark_sent(&mut saved, &first_id, before_midnight.date_naive());
        assert!(saved.last_sent.is_none());
        mark_sent(&mut saved, &new_id, after_midnight.date_naive());
        assert!(pending_package(&mut saved, after_midnight).is_none());
    }

    #[test]
    fn the_resource_block_names_the_client_machine_without_identifying_it() {
        assert_eq!(architecture("aarch64"), "arm64");
        assert_eq!(architecture("x86_64"), "x86_64");
        assert_eq!(architecture("x86"), "x86");
        assert_eq!(architecture("arm"), "arm");
        assert_eq!(architecture("powerpc64"), "unknown");
        assert_eq!(os_family("macos"), "macos");
        assert_eq!(os_family("linux"), "linux");
        assert_eq!(os_family("windows"), "windows");
        assert_eq!(os_family("freebsd"), "unknown");

        let block = resource();
        assert_eq!(block["architecture"], architecture(std::env::consts::ARCH));
        assert_eq!(block["os_family"], os_family(std::env::consts::OS));
        assert_eq!(block["install_method"], "unknown");
        let keys: Vec<&String> = block.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 4, "the block carries the four resource fields only: {keys:?}");
    }

    #[test]
    fn the_install_id_is_one_random_id_per_profile_data_folder() {
        let first_dir = tempfile::tempdir().unwrap();
        let first_path = first_dir.path().join("usage-stats.json");
        let first = install_id(&first_path).unwrap();
        assert_eq!(first.len(), 36, "{first}");
        assert!(uuid::Uuid::parse_str(&first).is_ok(), "{first}");
        assert_eq!(install_id(&first_path).unwrap(), first, "the same profile keeps its install ID");
        let second_dir = tempfile::tempdir().unwrap();
        let second = install_id(&second_dir.path().join("usage-stats.json")).unwrap();
        assert_ne!(second, first, "another profile gets its own install ID");
    }

    #[tokio::test]
    async fn a_package_is_not_sent_after_the_shared_answer_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage-stats.json");
        change_saved(&path, |saved| {
            saved.answer = Some(Answer::Declined);
            saved.package_id = Some("pending-package".into());
        }).unwrap();
        let body = package("install", "pending-package", Utc::now());
        let result = post(&path, "pending-package", body, "http://127.0.0.1:9/v1/telemetry").await;
        assert!(result.is_err(), "an opt-out that landed mid-flight cancels the send: {result:?}");
    }
}
