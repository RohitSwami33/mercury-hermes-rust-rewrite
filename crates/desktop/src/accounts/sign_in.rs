//! In-app sign-in for a CLI-backed provider: one attempt at a time, tied to the profile and the
//! account it was started for, judged by the CLI's exit status and the login it left behind.
use super::{Action, Mercury, Message, State, settings, ui};
use crate::appearance::text;
use crate::i18n::tr;
use mercury_engine::{CancellationToken, accounts::{self, Outcome, Start, Step}};
use iced::{Alignment, Color, Element, Fill, Font, Task, futures::{Stream, stream}, widget::{button, column, row, text_input}};
use std::path::{Path, PathBuf};

/// How many CLI output lines the card keeps.
const LINES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase { Starting, Running, Failed }

#[derive(Debug, Clone)]
pub(super) enum Progress {
    Started,
    Event(accounts::Event),
    Notice(String),
    Cancelling,
    Failed(Start),
    Done(Outcome),
}

/// One CLI sign-in, from the click that named its account to the moment it ends. It is the only
/// place the account and the running CLI live, so ending it is one call.
pub(super) struct Attempt {
    profile: PathBuf,
    provider: &'static str,
    /// The owner token: every attempt takes the next number, so a reply from an older one is dropped.
    generation: u64,
    phase: Phase,
    url: Option<String>,
    lines: Vec<String>,
    error: Option<String>,
    notice: Option<String>,
    cancel: CancellationToken,
    codes: async_channel::Sender<String>,
}

impl Attempt {
    /// Whether a reply with this generation still belongs to the attempt on screen. A reply for an
    /// attempt that another click replaced, or for a profile this window no longer shows, must
    /// never be applied: it would name one account and change another.
    fn owns(&self, profile: &Path, generation: u64) -> bool { self.generation == generation && self.profile == profile }
}
/// Whether this provider's CLI can be signed in here: it needs a login Mercury can drive, and the
/// selected profile's gateway must be on this computer. A remote viewer's terminal is elsewhere,
/// so it must not start (or inherit) the attempt.
pub(super) fn can_run(terminal: &crate::terminal::TerminalPane, id: &str) -> bool {
    accounts::provider(id).is_some_and(|provider| provider.login.is_some()) && terminal.local()
}

/// Start (or restart) the sign-in of `id`, replacing whatever attempt was on screen.
pub(super) fn begin(app: &mut Mercury, id: &'static str) -> Task<Message> {
    let Some(profile) = profile(app) else { return Task::none() };
    let (generation, cancel, codes) = replace(&mut app.accounts, profile.clone(), id);
    Task::run(drive(profile, id, cancel, codes), move |progress| Message::Account(Action::Progress(generation, progress)))
}

/// Replace whatever attempt there was, stopping its CLI, and return the new attempt's generation,
/// the token that stops it, and the channel its pasted codes arrive on.
fn replace(state: &mut State, profile: PathBuf, id: &'static str) -> (u64, CancellationToken, async_channel::Receiver<String>) {
    stop(&mut state.attempt);
    state.run += 1;
    let generation = state.run;
    state.code.clear();
    let cancel = CancellationToken::new();
    let (codes, code_input) = async_channel::bounded(1);
    state.attempt = Some(Attempt {
        profile, provider: id, generation, phase: Phase::Starting,
        url: None, lines: Vec::new(), error: None, notice: None, cancel: cancel.clone(), codes,
    });
    (generation, cancel, code_input)
}

/// End the attempt on screen, if any, and stop the CLI it started.
fn stop(attempt: &mut Option<Attempt>) {
    if let Some(attempt) = attempt.take() { attempt.cancel.cancel(); }
}

/// Keep the card's last few CLI lines; a sign-in can print a hundred.
fn keep_line(lines: &mut Vec<String>, line: String) {
    lines.push(line);
    if lines.len() > LINES { lines.remove(0); }
}

/// The profile this window shows, which owns every account on screen.
fn profile(app: &Mercury) -> Option<PathBuf> { app.library.as_ref().map(|library| library.root().to_owned()) }

/// Apply one progress report from the running CLI. Reports that belong to another profile or to a
/// replaced attempt are dropped silently.
pub(super) fn progress(app: &mut Mercury, generation: u64, progress: Progress) -> Task<Message> {
    let Some(profile) = profile(app) else { return Task::none() };
    let state = &mut app.accounts;
    if !state.attempt.as_ref().is_some_and(|attempt| attempt.owns(&profile, generation)) { return Task::none(); }
    if let Progress::Done(outcome) = progress {
        let attempt = state.attempt.take().expect("owned above");
        match outcome {
            Outcome::SignedIn(status) => state.notice = Some(connected(attempt.provider, &status)),
            Outcome::Cancelled => state.notice = Some(tr("Sign-in cancelled.").into()),
            Outcome::Failed(code) => state.error = Some(stopped(attempt.provider, code)),
            Outcome::Unconfirmed => state.error = Some(crate::tr_format!(
                "The {} CLI finished but no account was saved. Try again.",
                "{} CLI 已结束，但没有保存任何账户。请重试。",
                "{} CLI 已結束，但沒有儲存任何帳戶。請重試。", name(attempt.provider))),
        }
        return Task::none();
    }
    let attempt = state.attempt.as_mut().expect("owned above");
    match progress {
        Progress::Started => attempt.phase = Phase::Running,
        Progress::Cancelling => attempt.phase = Phase::Failed,
        Progress::Notice(notice) => attempt.notice = Some(notice),
        Progress::Failed(start) => {
            attempt.phase = Phase::Failed;
            attempt.error = Some(match start {
                Start::Missing => crate::tr_format!(
                    "The {} CLI is not installed. Install it, then sign in again.",
                    "未安装 {} CLI。请先安装，然后重新登录。",
                    "未安裝 {} CLI。請先安裝，然後重新登入。", name(attempt.provider)),
                Start::Unsupported => tr("This provider signs in from its own terminal.").into(),
                Start::Failed(reason) => reason,
            });
        }
        Progress::Event(event) => {
            if let Some(url) = event.url {
                if attempt.url.as_deref() != Some(url.as_str()) {
                    let _ = crate::open_url(&url);
                    attempt.url = Some(url);
                }
            }
            keep_line(&mut attempt.lines, event.line);
        }
        Progress::Done(..) => unreachable!("handled above"),
    }
    Task::none()
}
/// Send the pasted code to the waiting CLI.
pub(super) fn submit(app: &mut Mercury) -> Task<Message> {
    let state = &mut app.accounts;
    let code = state.code.trim().to_owned();
    if code.is_empty() { return Task::none(); }
    if let Some(attempt) = state.attempt.as_mut()
        && attempt.codes.try_send(code).is_ok()
    {
        state.code.clear();
    }
    Task::none()
}

/// Stop the CLI; the attempt reports `Cancelled` when it is gone.
pub(super) fn cancel(app: &mut Mercury) -> Task<Message> {
    if let Some(attempt) = app.accounts.attempt.as_mut() { attempt.cancel.cancel(); }
    Task::none()
}

/// Sign the same account in again, in the same login directory.
pub(super) fn retry(app: &mut Mercury) -> Task<Message> {
    let Some(id) = app.accounts.attempt.as_ref().map(|attempt| attempt.provider) else { return Task::none() };
    begin(app, id)
}

/// The profile's gateway went away: the home the CLI writes into has no owner left, so the attempt
/// ends with the process it started instead of reporting a sign-in nobody will read.
pub(super) fn gateway_down(app: &mut Mercury) -> Task<Message> {
    stop(&mut app.accounts.attempt);
    Task::none()
}

fn name(id: &str) -> &'static str { accounts::provider(id).map_or("", |provider| tr(provider.name)) }

fn connected(id: &str, status: &accounts::Status) -> String {
    match status.source.is_empty() {
        true => crate::tr_format!("{} connected.", "已连接 {}。", "已連線 {}。", name(id)),
        false => crate::tr_format!("{} connected · {}.", "已连接 {} · {}。", "已連線 {} · {}。", name(id), tr(&status.source)),
    }
}

fn stopped(id: &str, code: Option<i32>) -> String {
    match code {
        Some(code) => crate::tr_format!("The {} CLI stopped (exit {}).", "{} CLI 已停止（退出码 {}）。", "{} CLI 已停止（結束碼 {}）。", name(id), code),
        None => crate::tr_format!("The {} CLI was stopped.", "{} CLI 已被停止。", "{} CLI 已被停止。", name(id)),
    }
}
/// The CLI's progress as a stream the app can run: one attempt, ending when the CLI exits.
fn drive(profile: PathBuf, id: &'static str, cancel: CancellationToken, codes: async_channel::Receiver<String>) -> impl Stream<Item = Progress> {
    enum Drive { Start, Run(accounts::SignIn, bool, bool), Done }
    stream::unfold(Drive::Start, move |state| {
        let profile = profile.clone();
        let cancel = cancel.clone();
        let codes = codes.clone();
        async move {
            match state {
                Drive::Start => match accounts::SignIn::start(&profile, id).await {
                    Ok(sign_in) => Some((Progress::Started, Drive::Run(sign_in, false, true))),
                    Err(start) => Some((Progress::Failed(start), Drive::Done)),
                },
                // `cancelled`: the CLI was already asked to stop, so only its exit is left to read.
                // `open`: the code channel still has an owner, so selecting on it cannot spin.
                Drive::Run(mut sign_in, cancelled, open) => {
                    let step = if cancelled {
                        sign_in.next().await
                    } else {
                        tokio::select! {
                            _ = cancel.cancelled() => {
                                sign_in.cancel();
                                return Some((Progress::Cancelling, Drive::Run(sign_in, true, open)));
                            }
                            code = codes.recv(), if open => {
                                let (notice, open) = match code {
                                    Ok(code) => (match sign_in.submit(&code).await {
                                        Ok(()) => tr("Code sent to the CLI.").to_owned(),
                                        Err(_) => tr("The sign-in is no longer waiting for a code.").to_owned(),
                                    }, true),
                                    Err(_) => (tr("The sign-in is no longer waiting for a code.").to_owned(), false),
                                };
                                return Some((Progress::Notice(notice), Drive::Run(sign_in, false, open)));
                            }
                            step = sign_in.next() => step,
                        }
                    };
                    match step {
                        Step::Event(event) => Some((Progress::Event(event), Drive::Run(sign_in, cancelled, open))),
                        Step::Exited(outcome) => Some((Progress::Done(outcome), Drive::Done)),
                    }
                }
                Drive::Done => None,
            }
        }
    })
}
/// The sign-in card: what the CLI is doing, the page it named, its last lines, and the code box.
pub(super) fn card<'a>(attempt: &'a Attempt, code: &'a str, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    let provider = name(attempt.provider);
    let mut col = column![
        iced::widget::text(crate::tr_format!("Sign in with {name}", "使用 {name} 登录", "使用 {name} 登入", name = provider)).size(14).font(settings::semibold()),
    ].spacing(8);
    match attempt.phase {
        Phase::Starting => col = col.push(text(crate::tr_format!("Starting sign-in for {}…", "正在启动 {} 登录…", "正在啟動 {} 登入…", provider)).size(13).color(p.muted)),
        Phase::Running => col = col.push(text(tr("Waiting for the sign-in to finish…")).size(13).color(p.muted)),
        Phase::Failed => col = col.push(text(attempt.error.clone().unwrap_or_else(|| tr("The sign-in stopped.").into())).size(13).color(Color::from_rgb8(192, 71, 72))),
    }
    if let Some(url) = &attempt.url {
        col = col.push(row![button(text(tr("Open sign-in page")).size(12)).style(button::text).on_press(Message::Link(url.clone()))].spacing(8).align_y(Alignment::Center));
    }
    for line in &attempt.lines {
        col = col.push(text(line.clone()).size(11).font(Font::MONOSPACE).color(p.muted));
    }
    if attempt.phase != Phase::Failed {
        col = col.push(row![
            text_input(tr("Paste the code the sign-in page shows"), code).on_input(|value| Message::Account(Action::Code(value)))
                .on_submit(Message::Account(Action::Submit)).size(13).padding(6).width(Fill),
            button(text(tr("Submit code")).size(12)).padding([5, 12]).on_press(Message::Account(Action::Submit)),
        ].spacing(6).align_y(Alignment::Center));
    }
    if let Some(notice) = &attempt.notice {
        col = col.push(text(notice.clone()).size(12).color(p.muted));
    }
    let actions = match attempt.phase {
        Phase::Failed => row![button(text(tr("Try again")).size(12)).padding([5, 12]).on_press(Message::Account(Action::Retry))],
        _ => row![button(text(tr("Cancel sign-in")).size(12)).style(button::text).on_press(Message::Account(Action::CancelAttempt))],
    };
    col.push(actions).into()
}

#[cfg(test)]
mod tests;
