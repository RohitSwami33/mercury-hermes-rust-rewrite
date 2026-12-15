//! `hermes.desktop.long_frames.sum` (hermes_cli/observability/shared_metrics_desktop_frames.py):
//! how often the desktop window stutters, per UTC day, reported under the shared-metrics v4 contract.
//!
//! Only frames the window actually produced are timed. iced broadcasts `RedrawRequested` to raw event
//! subscriptions after `UserInterface::draw`, so the span from the instant carried by that event to
//! the moment this window handles it is the frame's foreground work: update, view, layout and draw.
//! That is the browser's long animation frame measured through rendering, which is what upstream
//! counts. Gaps between redraw requests are idle and are never a frame, and presentation is not
//! observable from an iced application, so neither is measured.
//!
//! A completed UTC day is frozen into `usage-frames.json` in the profile's data folder: one entry per
//! day, written under the same lock as the share answer, with a `package_id` that survives retries so a
//! lost acknowledgement is not a duplicate day. Delivery is its own package and its own request, so a
//! backend that refuses the histogram cannot take the day's ordinary activity package down with it.
//! Nothing is collected, kept or sent unless this profile answered Share.
//!
//! Every journal write re-reads the share answer under the journal's lock: consent and journal are
//! separate files, so a window still holding a stale answer would otherwise bring back the journal the
//! answering window deleted on withdrawal, and so would a delivery that completes after it.
//!
//! The open day has one slot in the journal and every window merges its own new counts into it, so two
//! windows of one profile report the day as one package. A window that restored the slot adds only what
//! it measured on top of it, and the slot is frozen once when the day rolls over.
use crate::i18n::tr;
use super::{Mercury, Message};
use chrono::{DateTime, Duration as Chrono, NaiveDate, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The journal lives beside the share answer, in this profile's own data folder.
pub(super) const FILE: &str = "usage-frames.json";
pub(super) const METRIC: &str = "hermes.desktop.long_frames.sum";
/// The closed duration buckets, smallest first. The browser reports frames of 50 ms or more, so
/// `50ms_to_100ms` is the mild band under the 100 ms slow-frame threshold and the rest match it.
pub(super) const BUCKETS: [&str; 5] = ["50ms_to_100ms", "100ms_to_250ms", "250ms_to_1s", "1s_to_5s", "gte_5s"];
/// Visible time is credited on this beat; the day's frames ride the same tick into the journal.
const TICK: Duration = Duration::from_secs(60);
/// Pending days are retried on this beat, apart from the daily activity package's own hour.
const DELIVER: Duration = Duration::from_secs(3600);
/// The tick period plus slack. A longer span means no tick ran in between, so the machine slept with
/// the window up: none of it was foreground time.
const MAX_CREDIT_MS: i64 = 2 * 60_000;
/// A frame that appears to have taken longer than this started before the machine slept; the draw
/// completed after the wake, so it is not a frame the person sat through.
const MAX_FRAME_MS: u64 = 5 * 60_000;
/// A claim older than this belongs to a window that is gone, so the day may be retried.
const CLAIM_SECS: i64 = 10 * 60;
/// Finished days are kept for retry, and days already reported are remembered, for this long.
const KEEP_DAYS: i64 = 8;

/// One day's histogram: closed bucket names, never capped, plus the day's visible time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Day {
    #[serde(default)]
    pub(super) day: String,
    /// Stable across retries of the same frozen day, so a lost acknowledgement is deduplicated.
    #[serde(default)]
    pub(super) package_id: String,
    #[serde(default)]
    pub(super) visible_ms: u64,
    #[serde(default)]
    pub(super) frames: BTreeMap<String, u64>,
}

impl Day {
    /// Nothing counted and no visible time: not worth a journal entry and not a package.
    fn is_empty(&self) -> bool {
        self.visible_ms == 0 && self.frames.is_empty()
    }

    /// What this window measured on top of a copy it restored from the journal. Two windows that
    /// restore the same copy must not both carry the restored counts into the finished day, so only the
    /// difference belongs to the window that measured it. A copy from another day is no baseline.
    fn on_top_of(&self, baseline: &Day) -> Day {
        let empty = Day::default();
        let baseline = if baseline.day == self.day { baseline } else { &empty };
        let frames = self.frames.iter()
            .filter_map(|(bucket, count)| {
                let mine = count.saturating_sub(baseline.frames.get(bucket).copied().unwrap_or_default());
                (mine > 0).then(|| (bucket.clone(), mine))
            })
            .collect();
        Day {
            day: self.day.clone(),
            package_id: String::new(),
            visible_ms: self.visible_ms.saturating_sub(baseline.visible_ms),
            frames,
        }
    }

    /// Fold another window's counts in: the open slot is one day shared by every window of the profile.
    fn plus(mut self, other: &Day) -> Day {
        self.visible_ms = self.visible_ms.saturating_add(other.visible_ms);
        for (bucket, count) in &other.frames {
            *self.frames.entry(bucket.clone()).or_default() += count;
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Claim {
    attempt: String,
    at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Journal {
    /// The day this profile is still collecting, written on every tick so a restart resumes it.
    #[serde(default)]
    today: Option<Day>,
    /// Finished days waiting for a report, one entry per UTC day.
    #[serde(default)]
    pending: Vec<Day>,
    /// Days already accepted, so a retried or second window cannot report them again.
    #[serde(default)]
    reported: BTreeMap<String, i64>,
    /// Days a window is sending right now. A second window skips them instead of sending in parallel.
    #[serde(default)]
    claims: BTreeMap<String, Claim>,
}

impl Journal {
    /// Move a day into the pending list. A day that was already reported is dropped: the backend's
    /// own per-day latch would discard it anyway, and a second row would be a duplicate day.
    fn freeze(&mut self, mut day: Day) {
        if day.day.is_empty() || self.reported.contains_key(&day.day) {
            return;
        }
        if let Some(existing) = self.pending.iter_mut().find(|entry| entry.day == day.day) {
            existing.visible_ms = existing.visible_ms.saturating_add(day.visible_ms);
            for (bucket, count) in std::mem::take(&mut day.frames) {
                *existing.frames.entry(bucket).or_default() += count;
            }
            return;
        }
        if day.package_id.is_empty() {
            day.package_id = uuid::Uuid::new_v4().to_string();
        }
        self.pending.push(day);
        self.pending.sort_by(|left, right| left.day.cmp(&right.day));
    }

    /// Take the open slot when it belongs to `day`. A slot another window already carried into the next
    /// day is left where it is: consuming it here would drop that window's checkpoint.
    fn take_open(&mut self, day: &str) -> Option<Day> {
        if self.today.as_ref().is_some_and(|open| open.day == day) {
            self.today.take()
        } else {
            None
        }
    }

    /// Claim the oldest day no other window is sending, so two windows never report one day twice.
    fn claim(&mut self, attempt: String, now: i64) -> Option<(Day, String)> {
        let day = self.pending.iter().find(|entry| !self.claims.contains_key(&entry.day))?.clone();
        self.claims.insert(day.day.clone(), Claim { attempt: attempt.clone(), at: now });
        Some((day, attempt))
    }

    fn accept(&mut self, day: &str, attempt: &str, now: i64) {
        if self.claims.get(day).map(|claim| claim.attempt.as_str()) != Some(attempt) {
            return;
        }
        self.claims.remove(day);
        self.pending.retain(|entry| entry.day != day);
        self.reported.insert(day.to_owned(), now);
    }

    fn release(&mut self, day: &str, attempt: &str) {
        if self.claims.get(day).map(|claim| claim.attempt.as_str()) == Some(attempt) {
            self.claims.remove(day);
        }
    }

    /// Forget claims whose window is gone and days too old to be reported, so the journal stays bounded.
    fn prune(&mut self, now: i64) {
        let now_at = DateTime::from_timestamp(now, 0).unwrap_or_else(Utc::now);
        let oldest = (now_at - Chrono::days(KEEP_DAYS)).date_naive().to_string();
        self.claims.retain(|_, claim| now - claim.at <= CLAIM_SECS);
        self.reported.retain(|day, _| day >= &oldest);
        self.pending.retain(|entry| entry.day >= oldest || self.claims.contains_key(&entry.day));
    }
}

fn journal_path(scope: &Path) -> PathBuf {
    scope.with_file_name(FILE)
}

fn read(path: &Path) -> Journal {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => Journal::default(),
    }
}

/// Read, change and durably replace the journal under the settings lock every window shares. An edit
/// that returns `None` leaves the journal untouched, so a write can be refused without recreating the
/// file it was meant to change.
fn locked<T>(path: &Path, edit: impl FnOnce(&mut Journal) -> Option<T>) -> Result<Option<(Journal, T)>, String> {
    let folder = path.parent().ok_or(tr("No settings folder was found."))?;
    std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    let _lock = super::credential_files::lock(path)?;
    let mut journal = read(path);
    let Some(result) = edit(&mut journal) else { return Ok(None) };
    let bytes = serde_json::to_vec(&journal).map_err(|error| error.to_string())?;
    super::credential_files::replace(path, &bytes)?;
    Ok(Some((journal, result)))
}

/// Seed or read a journal for fixtures.
#[cfg(test)]
fn change<T>(path: &Path, edit: impl FnOnce(&mut Journal) -> T) -> Result<(Journal, T), String> {
    Ok(locked(path, |journal| Some(edit(journal)))?.expect("an unguarded edit always writes"))
}

/// Edit the journal one scope keeps, but only while that scope still answers Share. The answer is read
/// again inside the journal's lock, because consent and journal are separate files: a window whose
/// cached answer went stale must not write the journal the answering window deleted on withdrawal, and
/// neither must a delivery that completes after it.
fn change_shared<T>(scope: &Path, edit: impl FnOnce(&mut Journal) -> T) -> Result<Option<(Journal, T)>, String> {
    locked(&journal_path(scope), |journal| super::usage_stats::shared(scope).then(|| edit(journal)))
}

/// The closed duration bucket of one frame, or `None` below the 50 ms the browser reports.
pub(super) fn bucket(ms: u64) -> Option<&'static str> {
    match ms {
        0..=49 => None,
        50..=99 => Some("50ms_to_100ms"),
        100..=249 => Some("100ms_to_250ms"),
        250..=999 => Some("250ms_to_1s"),
        1_000..=4_999 => Some("1s_to_5s"),
        _ => Some("gte_5s"),
    }
}

/// The closed visible-time bucket a day carries on every row, so a rate is computable.
pub(super) fn visible_bucket(visible_ms: u64) -> &'static str {
    match visible_ms {
        0 => "0",
        1..=299_999 => "lt_5m",
        300_000..=1_799_999 => "5m_to_30m",
        1_800_000..=7_199_999 => "30m_to_2h",
        7_200_000..=21_599_999 => "2h_to_6h",
        _ => "gte_6h",
    }
}

/// One metric row per bucket the day counted, or one `none` row for a visible day without long frames.
/// A day the window was never visible has no rows, so it is never reported at all.
fn rows(day: &Day) -> Vec<Value> {
    let visible = visible_bucket(day.visible_ms);
    let mut rows: Vec<Value> = day.frames.iter()
        .filter(|(bucket, count)| **count > 0 && BUCKETS.contains(&bucket.as_str()))
        .map(|(bucket, count)| json!({
            "name": METRIC,
            "type": "counter",
            "dimensions": { "frame_bucket": bucket, "visible_minutes_bucket": visible },
            "value": count,
        }))
        .collect();
    if rows.is_empty() && visible != "0" {
        rows.push(json!({
            "name": METRIC,
            "type": "counter",
            "dimensions": { "frame_bucket": "none", "visible_minutes_bucket": visible },
            "value": 1,
        }));
    }
    rows
}

/// One finished day as a v4 package covering that UTC day, in the same shape as the daily activity
/// package and with the same install ID and resource block. `None` for a day with nothing to report.
pub(super) fn package(install_id: &str, day: &Day, now: DateTime<Utc>) -> Option<Value> {
    let start = NaiveDate::parse_from_str(&day.day, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0)?;
    let end = start + Chrono::days(1);
    let metrics = rows(day);
    if metrics.is_empty() {
        return None;
    }
    let stamp = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Secs, true);
    Some(json!({
        "schema_version": "hermes.shared_metrics.v4",
        "package_id": day.package_id,
        "install_id": install_id,
        "period_start": stamp(Utc.from_utc_datetime(&start)),
        "period_end": stamp(Utc.from_utc_datetime(&end)),
        "generated_at": stamp(now),
        "resource": super::usage_stats::resource(),
        "metrics": metrics,
    }))
}

#[derive(Debug, Clone, Default)]
pub(super) struct State {
    /// The `usage-stats.json` this state answers to: this profile's share answer and install ID.
    scope: Option<PathBuf>,
    sharing: bool,
    /// The day still being collected.
    live: Day,
    /// The counts of `live` this window has already merged into the journal's open slot. Only what goes
    /// beyond this is its own new measurement, so a slot another window also wrote is never counted
    /// twice.
    written: Day,
    /// When the clock last credited this window as visible; `None` while it is hidden.
    since: Option<DateTime<Utc>>,
    /// The redraw that was last counted, so one frame is never counted twice.
    last_frame: Option<Instant>,
    journal: Journal,
    sending: bool,
}

impl State {
    pub fn load() -> Self {
        Self::open(super::usage_stats::path(), Utc::now())
    }

    /// Load a profile's scope: its share answer, its open day and its pending days.
    pub(super) fn open(scope: Option<PathBuf>, now: DateTime<Utc>) -> Self {
        let sharing = scope.as_deref().is_some_and(super::usage_stats::shared);
        let mut state = Self { scope, sharing, ..Self::default() };
        if sharing {
            state.resume(now);
        }
        state
    }

    #[cfg(test)]
    pub(super) fn sharing(&self) -> bool {
        self.sharing
    }

    /// Re-read the scope. Switching profiles loads the new profile's state (the old scope's journal is
    /// left untouched); revoking consent drops this one.
    pub(super) fn reload(&mut self) {
        self.reload_at(super::usage_stats::path(), Utc::now());
    }

    pub(super) fn reload_at(&mut self, scope: Option<PathBuf>, now: DateTime<Utc>) {
        if scope != self.scope {
            *self = Self::open(scope, now);
            return;
        }
        if !self.sharing && self.scope.as_deref().is_some_and(super::usage_stats::shared) {
            self.sharing = true;
            self.resume(now);
        } else if self.sharing && !self.scope.as_deref().is_some_and(super::usage_stats::shared) {
            self.revoke();
        }
    }

    /// Consent withdrawn: stop collecting and drop everything this scope kept.
    pub(super) fn revoke(&mut self) {
        self.sharing = false;
        if let Some(path) = self.scope.as_deref().map(journal_path) {
            // Delete under the journal's lock: a window that is mid-write either lands before this
            // delete and is dropped here, or lands after it and finds the withdrawn answer in
            // `change_shared` instead of recreating the file.
            if super::credential_files::lock(&path).is_ok() {
                let _ = std::fs::remove_file(path);
            }
        }
        self.live = Day::default();
        self.written = Day::default();
        self.journal = Journal::default();
        self.since = None;
        self.last_frame = None;
    }

    fn resume(&mut self, now: DateTime<Utc>) {
        let Some(scope) = self.scope.clone() else { return };
        let today = now.date_naive().to_string();
        // Nothing to consume or freeze: no lock and no write, so loading an empty profile leaves no file.
        let seen = read(&journal_path(&scope));
        if seen.today.is_none() {
            self.journal = seen;
            self.since = Some(now);
            return;
        }
        let at = now.timestamp();
        // Another window may checkpoint between any unlocked read and the lock, so the slot this window
        // consumes is the one the locked journal holds now: today's is continued here, an older day the
        // app stopped collecting is frozen, and a slot already carried past this window's day is left
        // where it is.
        match change_shared(&scope, |journal| {
            journal.prune(at);
            if let Some(stale) = journal.today.take_if(|slot| slot.day.as_str() < today.as_str()) {
                journal.freeze(stale);
            }
            // Today's slot stays in the journal: this window continues it and saves into it.
            journal.today.clone().filter(|slot| slot.day == today)
        }) {
            Ok(Some((journal, open))) => {
                self.journal = journal;
                if let Some(open) = open {
                    self.written = open.clone();
                    self.live = open;
                }
                self.since = Some(now);
            }
            Ok(None) => self.revoke(),
            Err(_) => {}
        }
    }

    /// Make `live` the day containing `now`, returning the day the clock just left.
    fn open_day(&mut self, now: DateTime<Utc>) -> Option<Day> {
        let today = now.date_naive().to_string();
        if self.live.day.is_empty() {
            self.live.day = today;
            return None;
        }
        if self.live.day == today {
            return None;
        }
        let finished = std::mem::replace(&mut self.live, Day { day: today, ..Day::default() });
        Some(finished)
    }

    /// Credit the visible span since the last beat, then move the clock. A span longer than the tick
    /// period plus slack means no beat ran, so the machine slept and none of it was foreground time.
    fn advance(&mut self, now: DateTime<Utc>, visible: bool) -> Option<Day> {
        if let Some(since) = self.since {
            if self.live.day.is_empty() {
                self.live.day = since.date_naive().to_string();
            }
            // A span longer than the tick period plus slack means no beat ran, so the machine slept
            // with the window up: none of it was foreground time. A span of zero or less means the
            // clock did not move forward, so there is nothing to credit either. Written as one range
            // so both edges of the rule are testable.
            let span = (now - since).num_milliseconds();
            if (1..=MAX_CREDIT_MS).contains(&span) {
                self.live.visible_ms = self.live.visible_ms.saturating_add(span as u64);
            }
        }
        self.since = visible.then_some(now);
        self.open_day(now)
    }

    /// Count one foreground frame and fold it into the day it was drawn in.
    pub(super) fn observe(&mut self, now: DateTime<Utc>, visible: bool, started: Instant, seen: Instant) {
        if !self.sharing {
            return;
        }
        let Some(ms) = seen.checked_duration_since(started).map(|span| span.as_millis() as u64) else { return };
        if ms > MAX_FRAME_MS || self.last_frame == Some(started) {
            return;
        }
        self.last_frame = Some(started);
        if let Some(day) = self.advance(now, visible) {
            self.freeze(day);
        }
        if !visible {
            return;
        }
        self.open_day(now);
        if let Some(bucket) = bucket(ms) {
            *self.live.frames.entry(bucket.to_owned()).or_default() += 1;
        }
    }

    /// The tick: credit visible time, settle a finished day and write the open one down.
    pub(super) fn tick(&mut self, now: DateTime<Utc>, visible: bool) -> Option<Day> {
        if !self.sharing {
            return None;
        }
        let finished = self.advance(now, visible);
        if let Some(day) = finished.clone() {
            self.freeze(day);
        }
        self.save(now);
        finished
    }

    /// Freeze a finished day and clear the open slot it came from, in one durable step. The slot holds
    /// what every window saved, so the finished day is that slot plus the counts this window measured on
    /// top of what it wrote; a window that freezes second finds the slot gone and adds only its own
    /// remainder.
    fn freeze(&mut self, day: Day) {
        let written = std::mem::take(&mut self.written);
        let fresh = day.on_top_of(&written);
        let Some(scope) = self.scope.clone() else { return };
        let stable = day.day.clone();
        match change_shared(&scope, |journal| {
            let total = journal.take_open(&stable)
                .unwrap_or_else(|| Day { day: stable.clone(), ..Day::default() })
                .plus(&fresh);
            if !total.is_empty() {
                journal.freeze(total);
            }
        }) {
            Ok(Some((journal, ()))) => self.journal = journal,
            Ok(None) => self.revoke(),
            Err(_) => {}
        }
    }

    /// Write the day still being collected down. The open slot is shared, so this merges the counts this
    /// window has not written yet into whatever another window already saved there instead of replacing
    /// it: one window's checkpoint never drops another window's measurements.
    fn save(&mut self, now: DateTime<Utc>) {
        let Some(scope) = self.scope.clone() else { return };
        let day = self.live.clone();
        if day.day != now.date_naive().to_string() || day.is_empty() {
            return;
        }
        let fresh = day.on_top_of(&self.written);
        let stable = day.day.clone();
        match change_shared(&scope, |journal| {
            let kept = journal.take_open(&stable);
            if kept.is_none() && journal.today.is_some() {
                // The slot belongs to another day, which its own window is collecting: keep it. This
                // tick's counts are not written, so they stay unmarked and are frozen with the day at
                // its rollover.
                return false;
            }
            let day_open = kept.unwrap_or_else(|| Day { day: stable.clone(), ..Day::default() });
            journal.today = Some(day_open.plus(&fresh)).filter(|open| !open.is_empty());
            true
        }) {
            Ok(Some((journal, persisted))) => {
                self.journal = journal;
                if persisted {
                    // Only the counts this edit actually put in the journal are written off.
                    self.written = day;
                }
            }
            Ok(None) => self.revoke(),
            Err(_) => {}
        }
    }

    /// Claim the oldest finished day, so exactly one window sends it.
    pub(super) fn claim(&mut self, now: DateTime<Utc>) -> Option<(Day, String)> {
        if !self.sharing {
            return None;
        }
        let scope = self.scope.clone()?;
        let at = now.timestamp();
        let (journal, claimed) = match change_shared(&scope, |journal| {
            journal.prune(at);
            journal.claim(uuid::Uuid::new_v4().to_string(), at)
        }) {
            Ok(Some(claimed)) => claimed,
            Ok(None) => { self.revoke(); return None }
            Err(_) => return None,
        };
        self.journal = journal;
        claimed
    }

    /// The backend took the day: latch it so it is never sent again.
    pub(super) fn accept(&mut self, day: &str, attempt: &str, now: DateTime<Utc>) -> Result<(), String> {
        let scope = self.scope.clone().ok_or(tr("No settings folder was found."))?;
        let at = now.timestamp();
        match change_shared(&scope, |journal| journal.accept(day, attempt, at)) {
            Ok(Some((journal, ()))) => { self.journal = journal; Ok(()) }
            Ok(None) => { self.revoke(); Ok(()) }
            Err(error) => Err(error),
        }
    }

    /// The report failed: release the claim so the same frozen day retries later.
    pub(super) fn release(&mut self, day: &str, attempt: &str) -> Result<(), String> {
        let scope = self.scope.clone().ok_or(tr("No settings folder was found."))?;
        match change_shared(&scope, |journal| journal.release(day, attempt)) {
            Ok(Some((journal, ()))) => { self.journal = journal; Ok(()) }
            Ok(None) => { self.revoke(); Ok(()) }
            Err(error) => Err(error),
        }
    }
}

/// Receives the redraw iced broadcasts after it has drawn the frame; the instant is the frame's start.
fn frame_event(event: iced::Event, _status: iced::event::Status, window: iced::window::Id) -> Option<Message> {
    match event {
        iced::Event::Window(iced::window::Event::RedrawRequested(started)) => {
            Some(Message::UsageFrames(Action::Frame { window, started, seen: Instant::now() }))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Action {
    /// A frame this window drew: the redraw started at `started` and reached this window at `seen`.
    Frame { window: iced::window::Id, started: Instant, seen: Instant },
    /// The minute beat: visible time, the day boundary and the journal.
    Tick,
    /// The hourly beat: report finished days, apart from the daily activity package.
    Deliver,
    Sent { day: String, attempt: String, result: Result<(), String> },
}

/// Only while this profile shares, and only for the main window: the HUD, quick entry and pet windows
/// are not the foreground desktop the histogram describes.
pub(super) fn subscription(app: &Mercury) -> iced::Subscription<Message> {
    if !app.usage_stats.sharing() {
        return iced::Subscription::none();
    }
    iced::Subscription::batch([
        iced::time::every(TICK).map(|_| Message::UsageFrames(Action::Tick)),
        iced::time::every(DELIVER).map(|_| Message::UsageFrames(Action::Deliver)),
        iced::event::listen_raw(frame_event),
    ])
}

/// One finished day's package. Consent, the claim and the install ID are read again here, so a window
/// that lost consent, or lost the claim to another window, cannot deliver for the old scope.
pub(super) async fn post(scope: &Path, day: &Day, attempt: &str, url: &str, now: DateTime<Utc>) -> Result<(), String> {
    if !super::usage_stats::shared(scope) {
        return Err(tr("Usage sharing settings changed before sending.").into());
    }
    if read(&journal_path(scope)).claims.get(&day.day).map(|claim| claim.attempt.as_str()) != Some(attempt) {
        return Err(tr("Another window took over this day before sending.").into());
    }
    let Some(body) = package(&super::usage_stats::install_id(scope)?, day, now) else { return Ok(()) };
    super::usage_stats::send(url, &body).await
}

pub(super) fn update(app: &mut Mercury, action: Action) -> iced::Task<Message> {
    let now = Utc::now();
    match action {
        Action::Frame { window, started, seen } => {
            let visible = !app.minimized && app.webview.window == Some(window);
            app.usage_frames.observe(now, visible, started, seen);
        }
        Action::Tick => {
            let visible = !app.minimized;
            app.usage_frames.tick(now, visible);
            // The window reports minimization where the platform supports it; re-read it on the beat so
            // a minimized interval is never credited as foreground time.
            if let Some(main) = app.webview.window {
                app.visibility_revision += 1;
                let revision = app.visibility_revision;
                return iced::window::is_minimized(main).map(move |minimized| Message::WindowMinimized(revision, minimized));
            }
        }
        Action::Deliver => {
            if app.usage_frames.sending || cfg!(test) {
                return iced::Task::none();
            }
            let Some((day, attempt)) = app.usage_frames.claim(now) else { return iced::Task::none() };
            let Some(scope) = app.usage_frames.scope.clone() else { return iced::Task::none() };
            app.usage_frames.sending = true;
            return iced::Task::perform(
                async move {
                    let result = post(&scope, &day, &attempt, super::usage_stats::ENDPOINT, now).await;
                    (day.day, attempt, result)
                },
                |(day, attempt, result)| Message::UsageFrames(Action::Sent { day, attempt, result }),
            );
        }
        Action::Sent { day, attempt, result } => {
            app.usage_frames.sending = false;
            let outcome = if result.is_ok() { app.usage_frames.accept(&day, &attempt, now) } else { app.usage_frames.release(&day, &attempt) };
            if let Err(error) = outcome {
                app.error(error);
            }
        }
    }
    iced::Task::none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn install_id() -> String {
        "3f6b1c7e-2f2a-4a9d-9d55-8a8f4d5c1a10".to_owned()
    }

    /// A profile folder whose share answer is `answer` ("shared"/"declined"/absent).
    fn scope(answer: Option<&str>) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage-stats.json");
        let saved = match answer {
            Some(answer) => json!({ "answer": answer, "install_id": install_id() }),
            None => json!({}),
        };
        std::fs::write(&path, saved.to_string()).unwrap();
        (dir, path)
    }

    fn at(text: &str) -> DateTime<Utc> {
        text.parse::<DateTime<Utc>>().unwrap()
    }

    fn mine(day: &str, visible_ms: u64, frames: &[(&str, u64)]) -> Day {
        Day {
            day: day.to_owned(),
            package_id: uuid::Uuid::new_v4().to_string(),
            visible_ms,
            frames: frames.iter().map(|(bucket, count)| ((*bucket).to_owned(), *count)).collect(),
        }
    }

    fn frame(ms: u64) -> (Instant, Instant) {
        let seen = Instant::now();
        (seen - Duration::from_millis(ms), seen)
    }

    #[test]
    fn bucket_edges_are_the_contract_edges() {
        assert_eq!(bucket(0), None);
        assert_eq!(bucket(49), None);
        assert_eq!(bucket(50), Some("50ms_to_100ms"), "a frame the browser reports at all is a long frame");
        assert_eq!(bucket(99), Some("50ms_to_100ms"));
        assert_eq!(bucket(100), Some("100ms_to_250ms"));
        assert_eq!(bucket(249), Some("100ms_to_250ms"));
        assert_eq!(bucket(250), Some("250ms_to_1s"));
        assert_eq!(bucket(999), Some("250ms_to_1s"));
        assert_eq!(bucket(1_000), Some("1s_to_5s"));
        assert_eq!(bucket(4_999), Some("1s_to_5s"));
        assert_eq!(bucket(5_000), Some("gte_5s"));
        assert_eq!(bucket(u64::MAX), Some("gte_5s"));
    }

    #[test]
    fn visible_minutes_buckets_are_the_upstream_edges() {
        assert_eq!(visible_bucket(0), "0");
        assert_eq!(visible_bucket(1), "lt_5m");
        assert_eq!(visible_bucket(299_999), "lt_5m");
        assert_eq!(visible_bucket(300_000), "5m_to_30m");
        assert_eq!(visible_bucket(1_799_999), "5m_to_30m");
        assert_eq!(visible_bucket(1_800_000), "30m_to_2h");
        assert_eq!(visible_bucket(7_199_999), "30m_to_2h");
        assert_eq!(visible_bucket(7_200_000), "2h_to_6h");
        assert_eq!(visible_bucket(21_599_999), "2h_to_6h");
        assert_eq!(visible_bucket(21_600_000), "gte_6h");
    }

    #[test]
    fn a_completed_utc_day_is_frozen_once_with_its_counts_and_visible_time() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T20:00:00Z"));
        let (started, seen) = frame(120);
        state.observe(at("2026-12-05T20:00:01Z"), true, started, seen);
        let (started, seen) = frame(40);
        state.observe(at("2026-12-05T20:00:02Z"), true, started, seen);
        state.tick(at("2026-12-05T20:01:00Z"), true);

        // The first frame of the next UTC day completes 2026-12-05.
        let (started, seen) = frame(300);
        state.observe(at("2026-12-06T00:00:01Z"), true, started, seen);
        let journal = read(&journal_path(&path));
        assert_eq!(journal.pending.len(), 1, "{journal:?}");
        assert_eq!(journal.pending[0].day, "2026-12-05");
        assert_eq!(journal.pending[0].frames.get("100ms_to_250ms"), Some(&1), "the 40 ms frame is not long");
        assert_eq!(journal.pending[0].visible_ms, 60_000, "the minute between the frame and the tick is credited");
        assert_eq!(journal.today, None, "the finished day does not stay open");

        // The rest of the new day is not folded into the finished one.
        state.tick(at("2026-12-06T00:01:00Z"), true);
        let journal = read(&journal_path(&path));
        assert_eq!(journal.pending[0].day, "2026-12-05");
        assert_eq!(journal.pending[0].frames.get("250ms_to_1s"), None);
        assert_eq!(journal.today.as_ref().and_then(|day| day.frames.get("250ms_to_1s")), Some(&1));
        assert_eq!(journal.today.as_ref().map(|day| day.day.as_str()), Some("2026-12-06"));
    }

    #[test]
    fn hidden_frames_and_suspended_spans_are_not_foreground_time() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        let (started, seen) = frame(400);
        state.observe(at("2026-12-05T10:00:01Z"), false, started, seen);
        assert!(state.live.frames.is_empty(), "a hidden window's frames are not counted");

        // A tick that runs half an hour late means no beat ran, so the machine slept with the window
        // up: none of the span is credited as foreground time.
        let mut slept = State::open(Some(path), at("2026-12-05T12:00:00Z"));
        slept.tick(at("2026-12-05T12:00:00Z"), true);
        slept.tick(at("2026-12-05T12:30:00Z"), true);
        assert_eq!(slept.live.visible_ms, 0, "{:?}", slept.live);
    }

    #[test]
    fn an_opted_out_profile_collects_nothing_and_keeps_no_journal() {
        let (_dir, path) = scope(Some("declined"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        let (started, seen) = frame(900);
        state.observe(at("2026-12-05T10:00:01Z"), true, started, seen);
        state.tick(at("2026-12-05T10:01:00Z"), true);
        assert!(!state.sharing());
        assert_eq!(state.live, Day::default());
        assert!(!journal_path(&path).exists(), "nothing is written for an opted-out profile");
        assert!(state.claim(at("2026-12-05T10:01:00Z")).is_none());
    }

    #[test]
    fn restart_resumes_the_open_day_and_retries_a_frozen_one() {
        let (_dir, path) = scope(Some("shared"));
        let mut first = State::open(Some(path.clone()), at("2026-12-05T09:00:00Z"));
        let (started, seen) = frame(150);
        first.observe(at("2026-12-05T09:00:01Z"), true, started, seen);
        first.tick(at("2026-12-05T09:01:00Z"), true);
        // Freeze yesterday's remainder by opening a later day, then write it as pending.
        let finished = first.tick(at("2026-12-06T09:00:00Z"), true).unwrap();
        assert_eq!(finished.day, "2026-12-05");
        first.tick(at("2026-12-06T09:01:00Z"), true);

        let journal = read(&journal_path(&path));
        assert_eq!(journal.pending.len(), 1);
        let frozen = journal.pending[0].clone();
        assert!(!frozen.package_id.is_empty());

        // Restarting resumes the open day without duplicating the frozen one.
        let mut restarted = State::open(Some(path.clone()), at("2026-12-06T09:30:00Z"));
        assert_eq!(restarted.live.day, "2026-12-06");
        assert_eq!(read(&journal_path(&path)).pending.len(), 1);
        assert_eq!(read(&journal_path(&path)).pending[0].visible_ms, frozen.visible_ms, "a restart never re-freezes the same day");

        // The retried package keeps the day's original id, so the backend sees the same day.
        let (day, attempt) = restarted.claim(at("2026-12-06T09:31:00Z")).unwrap();
        assert_eq!(day.package_id, frozen.package_id);
        let body = package(&install_id(), &day, at("2026-12-06T09:31:00Z")).unwrap();
        assert_eq!(body["package_id"], frozen.package_id);
        assert!(restarted.claim(at("2026-12-06T09:32:00Z")).is_none(), "a claimed day is not claimed again");

        restarted.release(&day.day, &attempt).unwrap();
        assert!(restarted.claim(at("2026-12-06T09:33:00Z")).is_some(), "a failed attempt retries the same day");
    }

    #[test]
    fn a_reported_day_is_never_reported_twice() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        change(&journal_path(&path), |journal| journal.freeze(mine("2026-12-05", 600_000, &[("50ms_to_100ms", 3)]))).unwrap();

        let (day, attempt) = state.claim(at("2026-12-05T11:00:00Z")).unwrap();
        state.accept(&day.day, &attempt, at("2026-12-05T11:00:00Z")).unwrap();
        assert!(state.claim(at("2026-12-05T12:00:00Z")).is_none(), "the day is latched after it is accepted");

        // A second window that froze more of the same day cannot reopen it.
        change(&journal_path(&path), |journal| journal.freeze(mine("2026-12-05", 60_000, &[("gte_5s", 1)]))).unwrap();
        let journal = read(&journal_path(&path));
        assert!(journal.pending.is_empty(), "{journal:?}");
        assert!(journal.reported.contains_key("2026-12-05"));
    }

    #[test]
    fn a_day_a_second_window_already_froze_is_merged_not_duplicated() {
        let (_dir, path) = scope(Some("shared"));
        change(&journal_path(&path), |journal| journal.freeze(mine("2026-12-05", 600_000, &[("50ms_to_100ms", 2)]))).unwrap();

        let mut state = State::open(Some(path.clone()), at("2026-12-05T23:00:00Z"));
        let mut finished = mine("2026-12-05", 60_000, &[("50ms_to_100ms", 1), ("1s_to_5s", 4)]);
        finished.package_id.clear();
        state.freeze(finished);

        let journal = read(&journal_path(&path));
        assert_eq!(journal.pending.len(), 1, "{journal:?}");
        assert_eq!(journal.pending[0].visible_ms, 660_000);
        assert_eq!(journal.pending[0].frames.get("50ms_to_100ms"), Some(&3));
        assert_eq!(journal.pending[0].frames.get("1s_to_5s"), Some(&4));
    }

    #[test]
    fn revoking_consent_stops_collection_and_drops_the_kept_days() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        let (started, seen) = frame(200);
        state.observe(at("2026-12-05T10:00:01Z"), true, started, seen);
        state.tick(at("2026-12-05T10:01:00Z"), true);
        assert!(journal_path(&path).exists());

        std::fs::write(&path, json!({ "answer": "declined" }).to_string()).unwrap();
        state.reload_at(Some(path.clone()), at("2026-12-05T10:02:00Z"));
        assert!(!state.sharing());
        assert!(!journal_path(&path).exists(), "the journal of the withdrawn scope is removed");
        assert_eq!(state.live, Day::default());

        // Nothing is counted or claimed for the old scope after the withdrawal.
        let (started, seen) = frame(200);
        state.observe(at("2026-12-05T10:03:00Z"), true, started, seen);
        assert_eq!(state.live, Day::default());
        assert!(state.claim(at("2026-12-05T10:04:00Z")).is_none());
    }

    #[test]
    fn switching_profiles_keeps_the_old_scope_and_starts_the_new_one_empty() {
        let (_old_dir, old) = scope(Some("shared"));
        let (_new_dir, new) = scope(Some("shared"));
        let mut state = State::open(Some(old.clone()), at("2026-12-05T10:00:00Z"));
        let (started, seen) = frame(300);
        state.observe(at("2026-12-05T10:00:01Z"), true, started, seen);
        state.tick(at("2026-12-05T10:01:00Z"), true);
        change(&journal_path(&old), |journal| journal.freeze(mine("2026-12-04", 60_000, &[("100ms_to_250ms", 1)]))).unwrap();

        // `reload` reads the profile this window now answers to; the old journal is not touched.
        state.reload_at(Some(new.clone()), at("2026-12-05T10:02:00Z"));
        assert_eq!(state.live, Day::default());
        assert!(read(&journal_path(&new)).pending.is_empty());
        assert_eq!(read(&journal_path(&old)).pending.len(), 1);
    }

    #[test]
    fn a_visible_day_without_long_frames_reports_none_and_an_invisible_day_reports_nothing() {
        let clean = package(&install_id(), &mine("2026-12-05", 600_000, &[]), at("2026-12-06T01:00:00Z")).unwrap();
        assert_eq!(clean["schema_version"], "hermes.shared_metrics.v4");
        assert_eq!(clean["period_start"], "2026-12-05T00:00:00Z");
        assert_eq!(clean["period_end"], "2026-12-06T00:00:00Z");
        assert_eq!(clean["metrics"], json!([{
            "name": METRIC, "type": "counter",
            "dimensions": { "frame_bucket": "none", "visible_minutes_bucket": "5m_to_30m" }, "value": 1,
        }]));
        if let Ok(path) = std::env::var("MERCURY_USAGE_FRAMES_NONE_OUT") { std::fs::write(path, clean.to_string()).unwrap(); }

        assert!(package(&install_id(), &mine("2026-12-05", 0, &[]), at("2026-12-06T01:00:00Z")).is_none());
    }

    #[test]
    fn a_days_counts_are_uncapped_and_every_row_carries_the_visible_time() {
        let day = mine("2026-12-05", 21_600_000, &[("50ms_to_100ms", 1), ("gte_5s", 12_000), ("bogus", 9)]);
        let body = package(&install_id(), &day, at("2026-12-06T01:00:00Z")).unwrap();
        let metrics = body["metrics"].as_array().unwrap();
        assert_eq!(metrics.len(), 2, "unknown buckets are dropped: {metrics:?}");
        assert_eq!(metrics[0]["dimensions"]["frame_bucket"], "50ms_to_100ms");
        assert_eq!(metrics[1]["value"], 12_000, "the day's count is never capped");
        for row in metrics {
            assert_eq!(row["dimensions"]["visible_minutes_bucket"], "gte_6h");
        }
        assert_eq!(body["install_id"], install_id());
        assert_eq!(body["resource"], super::super::usage_stats::resource());
        if let Ok(path) = std::env::var("MERCURY_USAGE_FRAMES_OUT") { std::fs::write(path, body.to_string()).unwrap(); }
    }

    #[test]
    fn only_a_redraw_of_the_main_window_counts_as_one_of_this_desktops_frames() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let file = crate::usage_stats::path().unwrap();
            crate::usage_stats::change_saved(&file, |saved| saved.answer = Some(crate::usage_stats::Answer::Shared)).unwrap();
            app.usage_stats.refresh_consent();
            app.usage_frames = State::load();
            let main = iced::window::Id::unique();
            app.webview.window = Some(main);
            app.minimized = false;

            // iced hands the redraw to raw subscriptions after it has drawn the frame; the event
            // carries the frame's start and this window captures the moment it arrives.
            let (started, _seen) = frame(120);
            let event = iced::Event::Window(iced::window::Event::RedrawRequested(started));
            let message = frame_event(event, iced::event::Status::Ignored, main).unwrap();
            let _ = app.update(message);
            assert_eq!(app.usage_frames.live.frames.get("100ms_to_250ms"), Some(&1), "the main window's frame is counted once");
            assert_eq!(app.usage_frames.live.frames.values().sum::<u64>(), 1, "the 120 ms frame is in one bucket");

            // The HUD, quick entry and pet windows are other windows, not the desktop being measured.
            let (started, seen) = frame(120);
            let _ = app.update(Message::UsageFrames(Action::Frame { window: iced::window::Id::unique(), started, seen }));
            assert_eq!(app.usage_frames.live.frames.values().sum::<u64>(), 1);

            // A minimized window has no foreground frames, even while it redraws.
            app.minimized = true;
            let (started, seen) = frame(120);
            let _ = app.update(Message::UsageFrames(Action::Frame { window: main, started, seen }));
            assert_eq!(app.usage_frames.live.frames.values().sum::<u64>(), 1);
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_backend_that_refuses_the_histogram_leaves_the_daily_package_alone() {
        use axum::{Json, Router, http::StatusCode, routing::post as route};

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let record = seen.clone();
        let app = Router::new().route("/v1/telemetry", route(move |Json(body): Json<Value>| {
            let record = record.clone();
            async move {
                let refused = body["schema_version"] == "hermes.shared_metrics.v4";
                record.lock().unwrap().push(body);
                // A backend that predates the v4 histogram refuses the whole package.
                if refused { StatusCode::UNPROCESSABLE_ENTITY } else { StatusCode::ACCEPTED }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/telemetry", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let now = at("2026-12-06T01:00:00Z");

        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), now);
        change(&journal_path(&path), |journal| journal.freeze(mine("2026-12-05", 600_000, &[("250ms_to_1s", 7)]))).unwrap();

        let (claimed, attempt) = state.claim(now).unwrap();
        assert!(post(&path, &claimed, &attempt, &url, now).await.is_err(), "the histogram is refused");
        state.release(&claimed.day, &attempt).unwrap();
        assert_eq!(read(&journal_path(&path)).pending.len(), 1, "the day is kept for a later backend");

        // The ordinary daily activity package still goes out to the same backend.
        let (saved, ()) = super::super::usage_stats::change_saved(&path, |saved| {
            saved.answer = Some(super::super::usage_stats::Answer::Shared);
            saved.package_id = Some("daily-package".into());
        }).unwrap();
        assert_eq!(saved.answer, Some(super::super::usage_stats::Answer::Shared));
        let daily = super::super::usage_stats::package(&install_id(), "daily-package", now);
        super::super::usage_stats::send(&url, &daily).await.expect("the daily package is accepted");
        let bodies = seen.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert_eq!(bodies[0]["schema_version"], "hermes.shared_metrics.v4");
        assert_eq!(bodies[1]["schema_version"], "hermes.shared_metrics.v3");
    }

    #[test]
    fn only_a_beat_no_longer_than_two_tick_periods_is_foreground_time() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        state.tick(at("2026-12-05T10:00:00Z"), true);
        // 90 s is longer than the tick period and shorter than the slack a beat without a sleep
        // covers, so the whole span was foreground time.
        state.tick(at("2026-12-05T10:01:30Z"), true);
        assert_eq!(state.live.visible_ms, 90_000, "{:?}", state.live);
        // 121 s with no beat in between means the machine slept: none of that span is credited.
        state.tick(at("2026-12-05T10:03:31Z"), true);
        assert_eq!(state.live.visible_ms, 90_000, "{:?}", state.live);
        // A span exactly at the limit still counts.
        state.tick(at("2026-12-05T10:03:31Z"), true);
        state.tick(at("2026-12-05T10:05:31Z"), true);
        assert_eq!(state.live.visible_ms, 210_000, "{:?}", state.live);
    }

    #[test]
    fn a_clock_that_moved_backwards_credits_nothing() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        state.tick(at("2026-12-05T10:00:00Z"), true);
        state.tick(at("2026-12-05T09:00:00Z"), true);
        assert_eq!(state.live.visible_ms, 0, "{:?}", state.live);
    }

    #[test]
    fn a_frame_started_before_a_sleep_is_not_one_the_person_sat_through() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        let (started, seen) = frame(200_000);
        state.observe(at("2026-12-05T10:00:05Z"), true, started, seen);
        assert_eq!(state.live.frames.get("gte_5s"), Some(&1), "a 200 s frame is inside the five minute limit");
        let (started, seen) = frame(300_000);
        state.observe(at("2026-12-05T10:00:06Z"), true, started, seen);
        assert_eq!(state.live.frames.get("gte_5s"), Some(&2), "exactly five minutes still counts");
        let (started, seen) = frame(300_001);
        state.observe(at("2026-12-05T10:00:07Z"), true, started, seen);
        assert_eq!(state.live.frames.get("gte_5s"), Some(&2), "five minutes and a millisecond started before a sleep");
    }

    #[test]
    fn one_redraw_reaching_the_window_twice_is_still_one_frame() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        let (started, seen) = frame(120);
        state.observe(at("2026-12-05T10:00:01Z"), true, started, seen);
        state.observe(at("2026-12-05T10:00:01Z"), true, started, seen);
        assert_eq!(state.live.frames.get("100ms_to_250ms"), Some(&1), "the same redraw is counted once");
        assert_eq!(state.live.frames.values().sum::<u64>(), 1);
    }

    #[test]
    fn prune_forgets_old_days_and_releases_a_claim_a_gone_window_left() {
        let now = at("2026-12-05T10:00:00Z").timestamp();
        let mut journal = Journal::default();
        journal.freeze(mine("2026-11-20", 60_000, &[("gte_5s", 1)]));
        journal.freeze(mine("2026-12-04", 60_000, &[("gte_5s", 1)]));
        journal.reported.insert("2026-11-21".to_owned(), now);
        journal.reported.insert("2026-12-04".to_owned(), now);
        journal.claims.insert("2026-12-04".to_owned(), Claim { attempt: "live".to_owned(), at: now - 300 });
        journal.claims.insert("2026-11-20".to_owned(), Claim { attempt: "gone".to_owned(), at: now - 3_600 });
        journal.prune(now);

        assert_eq!(journal.pending.len(), 1, "{journal:?}");
        assert_eq!(journal.pending[0].day, "2026-12-04", "a day older than the kept window is forgotten");
        let reported: Vec<&String> = journal.reported.keys().collect();
        assert_eq!(reported, vec!["2026-12-04"], "a latch older than the kept window is forgotten");
        assert!(journal.claims.contains_key("2026-12-04"), "a claim a window is still working on survives");
        assert!(!journal.claims.contains_key("2026-11-20"), "a claim older than the claim window is released");
    }

    #[test]
    fn a_bucket_the_day_never_counted_is_not_a_row() {
        let day = mine("2026-12-05", 600_000, &[("50ms_to_100ms", 0), ("gte_5s", 2)]);
        let body = package(&install_id(), &day, at("2026-12-06T01:00:00Z")).unwrap();
        let metrics = body["metrics"].as_array().unwrap();
        assert_eq!(metrics.len(), 1, "an empty bucket is not a row: {metrics:?}");
        assert_eq!(metrics[0]["dimensions"]["frame_bucket"], "gte_5s");
    }

    #[test]
    fn the_first_frame_after_midnight_opens_the_new_day() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T23:59:00Z"));
        let (started, seen) = frame(120);
        state.observe(at("2026-12-06T00:00:01Z"), true, started, seen);
        assert_eq!(state.live.day, "2026-12-06", "the frame belongs to the new UTC day");
        assert_eq!(state.live.frames.get("100ms_to_250ms"), Some(&1));
    }

    #[test]
    fn a_day_a_stopped_window_left_open_is_frozen_on_the_next_start() {
        let (_dir, path) = scope(Some("shared"));
        change(&journal_path(&path), |journal| {
            journal.today = Some(mine("2026-12-04", 120_000, &[("gte_5s", 3)]));
        }).unwrap();
        let state = State::open(Some(path.clone()), at("2026-12-05T09:00:00Z"));
        let journal = read(&journal_path(&path));
        assert_eq!(journal.today, None, "the day the window stopped in is not collected again");
        assert_eq!(journal.pending.len(), 1, "{journal:?}");
        assert_eq!(journal.pending[0].day, "2026-12-04");
        assert_eq!(state.live, Day::default(), "the new day starts empty");
    }

    #[test]
    fn a_day_with_visible_time_or_long_frames_is_frozen_and_an_empty_one_is_not() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        state.freeze(mine("2026-12-04", 600_000, &[]));
        assert_eq!(read(&journal_path(&path)).pending.len(), 1, "visible time alone is a day worth reporting");
        state.freeze(mine("2026-12-03", 0, &[("gte_5s", 1)]));
        assert_eq!(read(&journal_path(&path)).pending.len(), 2, "long frames alone are a day worth reporting");
        state.freeze(Day::default());
        assert_eq!(read(&journal_path(&path)).pending.len(), 2, "a day with nothing counted is not kept");
    }

    #[test]
    fn only_todays_day_with_something_to_report_is_written_as_the_open_slot() {
        let now = at("2026-12-05T10:00:00Z");

        // A live day from yesterday is never written back as today's open day.
        let (_a, stale) = scope(Some("shared"));
        let mut state = State::open(Some(stale.clone()), now);
        state.live = mine("2026-12-04", 60_000, &[("gte_5s", 1)]);
        state.save(now);
        assert_eq!(read(&journal_path(&stale)).today, None, "a finished day is not reopened");

        // A day with nothing counted and no visible time is not written at all.
        let (_b, empty) = scope(Some("shared"));
        let mut state = State::open(Some(empty.clone()), now);
        state.save(now);
        assert!(!journal_path(&empty).exists(), "an empty day keeps no journal");

        // Today with nothing counted and no visible time is not written either.
        let (_e, quiet) = scope(Some("shared"));
        let mut state = State::open(Some(quiet.clone()), now);
        state.live = mine("2026-12-05", 0, &[]);
        state.save(now);
        assert!(!journal_path(&quiet).exists(), "an empty today keeps no journal");

        // Visible time alone is the open day's data, even with no long frames.
        let (_f, seen) = scope(Some("shared"));
        let mut state = State::open(Some(seen.clone()), now);
        state.live = mine("2026-12-05", 1_000, &[]);
        state.save(now);
        let kept = read(&journal_path(&seen)).today.map(|day| day.visible_ms);
        assert_eq!(kept, Some(1_000), "a credited span alone is saved");

        // Long frames without a credited span are still the open day's data.
        let (_c, framed) = scope(Some("shared"));
        let mut state = State::open(Some(framed.clone()), now);
        state.live = mine("2026-12-05", 0, &[("gte_5s", 2)]);
        state.save(now);
        let kept = read(&journal_path(&framed)).today.and_then(|day| day.frames.get("gte_5s").copied());
        assert_eq!(kept, Some(2), "frames without a credited span are still saved");

        // A window with nothing of its own leaves the slot another window filled alone.
        let (_d, shared) = scope(Some("shared"));
        change(&journal_path(&shared), |journal| {
            journal.pending.push(mine("2026-12-04", 60_000, &[("gte_5s", 1)]));
            journal.today = Some(mine("2026-12-05", 60_000, &[("gte_5s", 1)]));
        }).unwrap();
        let mut state = State::open(Some(shared.clone()), now);
        state.live = Day::default();
        state.save(now);
        let journal = read(&journal_path(&shared));
        assert_eq!(journal.today.as_ref().map(|day| day.visible_ms), Some(60_000), "the slot is left alone");
        assert_eq!(journal.pending.len(), 1, "the other window's day is kept");
    }

    #[test]
    fn opening_the_next_day_closes_the_old_one_and_starts_the_new_one_under_its_own_date() {
        let (_dir, path) = scope(Some("shared"));
        let mut state = State::open(Some(path), at("2026-12-05T23:59:00Z"));
        state.live = mine("2026-12-05", 60_000, &[("gte_5s", 2)]);
        let finished = state.open_day(at("2026-12-06T00:00:30Z")).unwrap();
        assert_eq!(finished.day, "2026-12-05", "the day that just ended is handed back");
        assert_eq!(finished.visible_ms, 60_000);
        assert_eq!(state.live.day, "2026-12-06", "the new day carries its own date");
        assert!(state.live.frames.is_empty() && state.live.visible_ms == 0, "the new day starts with no counts");
        assert!(state.open_day(at("2026-12-06T00:01:00Z")).is_none(), "the day it is already on is not closed again");
    }

    #[test]
    fn a_fresh_answer_starts_the_collector_and_a_withdrawal_drops_the_kept_day() {
        let (_dir, path) = scope(Some("declined"));
        let mut state = State::open(Some(path.clone()), at("2026-12-05T10:00:00Z"));
        assert!(!state.sharing());

        // Reading a declined answer again is not an answer: the profile stays uncollected.
        state.reload_at(Some(path.clone()), at("2026-12-05T10:00:30Z"));
        assert!(!state.sharing(), "a profile that declined is not started by re-reading the answer");

        // The profile answered Share since this window read the file: collecting starts.
        std::fs::write(&path, json!({ "answer": "shared" }).to_string()).unwrap();
        state.reload_at(Some(path.clone()), at("2026-12-05T10:01:00Z"));
        assert!(state.sharing(), "a fresh Share answer starts the collector");

        // A second read of the same answer changes nothing: the journal and the open day survive.
        let (started, seen) = frame(200);
        state.observe(at("2026-12-05T10:01:30Z"), true, started, seen);
        state.tick(at("2026-12-05T10:02:00Z"), true);
        assert!(journal_path(&path).exists());
        state.reload_at(Some(path.clone()), at("2026-12-05T10:03:00Z"));
        assert!(state.sharing() && journal_path(&path).exists(), "the same answer keeps the kept day");
        assert_eq!(state.live.frames.get("100ms_to_250ms"), Some(&1));

        // A withdrawal stops collection and drops this scope's journal.
        std::fs::write(&path, json!({ "answer": "declined" }).to_string()).unwrap();
        state.reload_at(Some(path.clone()), at("2026-12-05T10:04:00Z"));
        assert!(!state.sharing());
        assert!(!journal_path(&path).exists(), "the withdrawn scope's journal is removed");
        assert_eq!(state.live, Day::default());
    }

    #[test]
    fn reload_follows_the_profiles_saved_answer() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let file = crate::usage_stats::path().unwrap();
            crate::usage_stats::change_saved(&file, |saved| saved.answer = Some(crate::usage_stats::Answer::Shared)).unwrap();
            app.usage_frames.reload();
            assert!(app.usage_frames.sharing(), "a profile that answered Share starts collecting");
            crate::usage_stats::change_saved(&file, |saved| saved.answer = Some(crate::usage_stats::Answer::Declined)).unwrap();
            app.usage_frames.reload();
            assert!(!app.usage_frames.sharing(), "a profile that withdrew stops collecting");
        });
    }

    #[test]
    fn only_a_sharing_profile_subscribes_to_frames() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let file = crate::usage_stats::path().unwrap();
            crate::usage_stats::change_saved(&file, |saved| saved.answer = Some(crate::usage_stats::Answer::Declined)).unwrap();
            app.usage_stats.refresh_consent();
            assert_eq!(subscription(&app).units(), 0, "an opted-out profile runs no frame subscription");
            crate::usage_stats::change_saved(&file, |saved| saved.answer = Some(crate::usage_stats::Answer::Shared)).unwrap();
            app.usage_stats.refresh_consent();
            assert_eq!(subscription(&app).units(), 3, "the minute beat, the hourly beat and the redraw listener");
        });
    }

    #[test]
    fn the_minute_beat_credits_a_visible_window_and_asks_again_for_a_minimized_one() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let file = crate::usage_stats::path().unwrap();
            crate::usage_stats::change_saved(&file, |saved| saved.answer = Some(crate::usage_stats::Answer::Shared)).unwrap();
            app.usage_stats.refresh_consent();
            app.usage_frames = State::load();
            app.minimized = true;
            let _ = app.update(Message::UsageFrames(Action::Tick));
            assert!(app.usage_frames.since.is_none(), "a minimized window is not credited as visible");

            app.minimized = false;
            let _ = app.update(Message::UsageFrames(Action::Tick));
            assert!(app.usage_frames.since.is_some(), "a visible window's next span is credited");

            app.webview.window = Some(iced::window::Id::unique());
            app.visibility_revision = 7;
            let _ = app.update(Message::UsageFrames(Action::Tick));
            assert_eq!(app.visibility_revision, 8, "each beat asks the platform about minimization again");
        });
    }

    #[test]
    fn a_finished_day_is_not_delivered_from_a_test_build() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let file = crate::usage_stats::path().unwrap();
            crate::usage_stats::change_saved(&file, |saved| saved.answer = Some(crate::usage_stats::Answer::Shared)).unwrap();
            app.usage_stats.refresh_consent();
            change(&journal_path(&file), |journal| journal.freeze(mine("2026-12-04", 60_000, &[("gte_5s", 1)]))).unwrap();
            app.usage_frames = State::load();
            let _ = app.update(Message::UsageFrames(Action::Deliver));
            assert!(!app.usage_frames.sending, "no request leaves a test build");
            assert!(!read(&journal_path(&file)).claims.contains_key("2026-12-04"), "no day is claimed either");
        });
    }

    #[test]
    fn closing_a_minimized_window_credits_no_visible_time() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            let file = crate::usage_stats::path().unwrap();
            crate::usage_stats::change_saved(&file, |saved| saved.answer = Some(crate::usage_stats::Answer::Shared)).unwrap();
            app.usage_stats.refresh_consent();
            app.usage_frames = State::load();
            app.minimized = true;
            let _ = app.update(Message::Close);
            assert!(app.usage_frames.since.is_none(), "a window closed while minimized was not visible");
        });
    }

    #[test]
    fn only_the_counts_a_window_added_survive_the_restored_copy() {
        let baseline = mine("2026-12-05", 1_000, &[("gte_5s", 3), ("1s_to_5s", 1)]);
        let live = mine("2026-12-05", 1_600, &[("gte_5s", 3), ("1s_to_5s", 2)]);
        let added = live.on_top_of(&baseline);
        assert_eq!(added.day, "2026-12-05");
        assert_eq!(added.visible_ms, 600);
        assert_eq!(added.frames.len(), 1, "only the bucket this window added: {:?}", added.frames);
        assert_eq!(added.frames.get("1s_to_5s"), Some(&1));
        assert!(added.package_id.is_empty(), "a window's own counts mint no package id");
        assert!(live.on_top_of(&live).is_empty(), "a copy of the baseline adds nothing");
        let behind = mine("2026-12-05", 10, &[("gte_5s", 1)]);
        assert!(behind.on_top_of(&baseline).is_empty(), "a copy behind the baseline adds nothing");
        let frames_only = mine("2026-12-05", 1_000, &[("gte_5s", 4)]);
        assert!(!frames_only.on_top_of(&baseline).is_empty(), "a frame without visible time is a measurement");
        let yesterday = mine("2026-12-04", 60_000, &[("gte_5s", 9)]);
        assert_eq!(live.on_top_of(&yesterday).visible_ms, 1_600, "a copy from another day is no baseline");
        assert_eq!(live.on_top_of(&yesterday).frames.get("1s_to_5s"), Some(&2));
    }

    #[test]
    fn the_open_slot_is_taken_only_for_the_day_that_asks_for_it() {
        let mut journal = Journal::default();
        journal.today = Some(mine("2026-12-05", 1_000, &[("gte_5s", 1)]));
        assert_eq!(journal.take_open("2026-12-06"), None, "a slot the next day already owns is left alone");
        assert_eq!(journal.today.as_ref().map(|day| day.day.as_str()), Some("2026-12-05"), "{journal:?}");
        assert_eq!(journal.take_open("2026-12-05").map(|day| day.visible_ms), Some(1_000));
        assert_eq!(journal.today, None);
        assert_eq!(journal.take_open("2026-12-05"), None, "a slot is taken once");
    }

    #[test]
    fn a_deferred_tick_still_freezes_its_own_counts_at_the_rollover() {
        let (_dir, path) = scope(Some("shared"));
        change(&journal_path(&path), |journal| {
            journal.today = Some(mine("2026-12-06", 1_000, &[("100ms_to_250ms", 1)]));
        }).unwrap();
        let mut state = State::open(Some(path.clone()), at("2026-12-05T23:59:00Z"));
        state.live = mine("2026-12-05", 0, &[("250ms_to_1s", 1)]);
        state.save(at("2026-12-05T23:59:30Z"));

        // The tick that lands after midnight freezes day 1, which still carries the deferred frame.
        state.since = None;
        state.tick(at("2026-12-06T00:00:30Z"), true);
        let journal = read(&journal_path(&path));
        let pending = journal.pending.iter().find(|day| day.day == "2026-12-05").expect("day 1 is pending");
        assert_eq!(pending.frames.get("250ms_to_1s"), Some(&1), "the deferred frame is not lost: {journal:?}");
        assert_eq!(journal.today.as_ref().map(|day| day.day.as_str()), Some("2026-12-06"), "and day 2's slot is kept");
    }

    #[test]
    fn a_tick_from_an_older_day_does_not_roll_the_slot_back() {
        let (_dir, path) = scope(Some("shared"));
        change(&journal_path(&path), |journal| {
            journal.today = Some(mine("2026-12-06", 1_000, &[("100ms_to_250ms", 1)]));
        }).unwrap();
        let mut state = State::open(Some(path.clone()), at("2026-12-05T23:59:00Z"));
        state.live = mine("2026-12-05", 0, &[("250ms_to_1s", 1)]);
        state.save(at("2026-12-05T23:59:30Z"));
        let slot = read(&journal_path(&path)).today.unwrap();
        assert_eq!(slot.day, "2026-12-06", "the newer day's slot is kept: {slot:?}");
        assert_eq!(slot.frames.get("100ms_to_250ms"), Some(&1), "and its frame survives: {slot:?}");
    }

    #[test]
    fn a_resume_keeps_a_slot_another_window_already_moved_to_the_next_day() {
        let (_dir, path) = scope(Some("shared"));
        change(&journal_path(&path), |journal| {
            journal.today = Some(mine("2026-12-06", 1_000, &[("100ms_to_250ms", 1)]));
        }).unwrap();
        let state = State::open(Some(path.clone()), at("2026-12-05T23:59:00Z"));
        let journal = read(&journal_path(&path));
        assert_eq!(journal.today.as_ref().map(|day| day.day.as_str()), Some("2026-12-06"), "the newer slot is left alone");
        assert_eq!(journal.pending.len(), 0, "and it is not frozen as a finished day: {journal:?}");
        assert!(state.live.day.is_empty(), "the window does not adopt another day's open day");
    }

    #[test]
    fn a_late_rollover_keeps_the_new_day_another_window_already_checkpointed() {
        let (_dir, path) = scope(Some("shared"));
        change(&journal_path(&path), |journal| {
            journal.today = Some(mine("2026-12-05", 60_000, &[("gte_5s", 1)]));
        }).unwrap();
        let before = at("2026-12-05T23:59:00Z");
        let after = at("2026-12-06T00:00:30Z");
        let mut first = State::open(Some(path.clone()), before);
        let mut second = State::open(Some(path.clone()), before);

        // The first window rolls over and checkpoints a frame for the new day.
        first.since = None;
        let (started, seen) = frame(120);
        first.observe(after, true, started, seen);
        first.tick(at("2026-12-06T00:01:00Z"), true);
        let slot = read(&journal_path(&path)).today.unwrap();
        assert_eq!(slot.day, "2026-12-06", "{slot:?}");
        assert_eq!(slot.frames.get("100ms_to_250ms"), Some(&1), "{slot:?}");

        // The second window rolls over late: freezing the old day must leave the new day's slot alone.
        second.since = None;
        let (started, seen) = frame(300);
        second.observe(at("2026-12-06T00:02:00Z"), true, started, seen);
        second.tick(at("2026-12-06T00:02:30Z"), true);
        let journal = read(&journal_path(&path));
        let slot = journal.today.clone().unwrap();
        assert_eq!(slot.day, "2026-12-06");
        assert_eq!(slot.frames.get("100ms_to_250ms"), Some(&1), "the earlier checkpoint survives: {slot:?}");
        assert_eq!(slot.frames.get("250ms_to_1s"), Some(&1), "and the late one is added");
        assert_eq!(journal.pending.len(), 1, "the old day is still frozen once: {journal:?}");
        assert_eq!(journal.pending[0].day, "2026-12-05");
    }

    #[test]
    fn two_windows_saving_the_open_day_keep_each_others_counts() {
        let (_dir, path) = scope(Some("shared"));
        let now = at("2026-12-05T10:00:00Z");
        let mut first = State::open(Some(path.clone()), now);
        let mut second = State::open(Some(path.clone()), now);

        // The first window draws a 120 ms frame and checkpoints on close.
        let (started, seen) = frame(120);
        first.observe(at("2026-12-05T10:00:01Z"), true, started, seen);
        first.tick(at("2026-12-05T10:00:02Z"), true);
        let slot = read(&journal_path(&path)).today.unwrap();
        assert_eq!(slot.frames.get("100ms_to_250ms"), Some(&1), "{slot:?}");

        // The second window, still open, saves a 300 ms frame: the slot carries both frames.
        let (started, seen) = frame(300);
        second.observe(at("2026-12-05T10:00:03Z"), true, started, seen);
        second.tick(at("2026-12-05T10:00:04Z"), true);
        let slot = read(&journal_path(&path)).today.unwrap();
        assert_eq!(slot.frames.get("100ms_to_250ms"), Some(&1), "the closed window's frame survives: {slot:?}");
        assert_eq!(slot.frames.get("250ms_to_1s"), Some(&1), "and the new one is added");
        assert_eq!(slot.visible_ms, 6_000, "both windows' credited spans are kept: {slot:?}");

        // A second checkpoint from the first window adds only the span since its last one (3 s), not
        // the frame it already wrote nor the counts it wrote the first time.
        first.tick(at("2026-12-05T10:00:05Z"), true);
        let slot = read(&journal_path(&path)).today.unwrap();
        assert_eq!(slot.frames.get("100ms_to_250ms"), Some(&1), "a repeated checkpoint does not double the frame");
        assert_eq!(slot.visible_ms, 9_000, "only the new span is added: {slot:?}");
    }

    #[test]
    fn a_window_holding_a_stale_answer_cannot_recreate_a_revoked_journal() {
        let (_dir, path) = scope(Some("shared"));
        let now = at("2026-12-05T10:00:00Z");
        let mut first = State::open(Some(path.clone()), now);
        let mut second = State::open(Some(path.clone()), now);
        let (started, seen) = frame(120);
        first.observe(at("2026-12-05T10:00:30Z"), true, started, seen);
        first.tick(at("2026-12-05T10:01:00Z"), true);
        second.tick(at("2026-12-05T10:01:00Z"), true);
        assert!(journal_path(&path).exists(), "a sharing profile keeps its open day");

        // The first window answers No thanks: the answer flips and that window drops the journal.
        crate::usage_stats::change_saved(&path, |saved| saved.answer = Some(crate::usage_stats::Answer::Declined)).unwrap();
        first.reload_at(Some(path.clone()), at("2026-12-05T10:02:00Z"));
        assert!(!journal_path(&path).exists(), "the withdrawal drops the journal");

        // The second window still caches Share, and its next beat must not bring the journal back.
        second.tick(at("2026-12-05T10:02:30Z"), true);
        assert!(!journal_path(&path).exists(), "a stale window must not recreate the journal");
        assert!(!second.sharing(), "and it stops collecting once it reads the answer");
    }

    #[test]
    fn a_delivery_that_finishes_after_the_withdrawal_latches_nothing_and_recreates_nothing() {
        let (_dir, path) = scope(Some("shared"));
        let now = at("2026-12-05T10:00:00Z");
        change(&journal_path(&path), |journal| journal.freeze(mine("2026-12-04", 60_000, &[("gte_5s", 1)]))).unwrap();
        let mut window = State::open(Some(path.clone()), now);
        let (day, attempt) = window.claim(now).unwrap();
        assert_eq!(day.day, "2026-12-04");

        // The profile withdraws while the package is in flight, and the journal goes with it.
        crate::usage_stats::change_saved(&path, |saved| saved.answer = Some(crate::usage_stats::Answer::Declined)).unwrap();
        std::fs::remove_file(journal_path(&path)).unwrap();

        // The acknowledgement lands afterwards: nothing to latch, nothing to recreate.
        window.accept(&day.day, &attempt, now).unwrap();
        assert!(!journal_path(&path).exists(), "a late acknowledgement must not recreate the journal");
        assert!(!window.sharing());
        assert!(window.claim(now).is_none(), "and nothing is left to claim");
    }

    #[test]
    fn two_windows_that_restore_the_same_day_freeze_it_once() {
        let (_dir, path) = scope(Some("shared"));
        change(&journal_path(&path), |journal| {
            journal.today = Some(mine("2026-12-05", 60_000, &[("gte_5s", 1)]));
        }).unwrap();
        let before = at("2026-12-05T23:59:00Z");
        let after = at("2026-12-06T00:00:30Z");
        let mut first = State::open(Some(path.clone()), before);
        let mut second = State::open(Some(path.clone()), before);
        first.since = None;
        second.since = None;
        first.tick(after, true);
        second.tick(after, true);

        let journal = read(&journal_path(&path));
        assert_eq!(journal.pending.len(), 1, "one day, one pending package: {journal:?}");
        assert_eq!(journal.pending[0].day, "2026-12-05");
        assert_eq!(journal.pending[0].visible_ms, 60_000, "the restored minute is kept once");
        assert_eq!(journal.pending[0].frames.get("gte_5s"), Some(&1), "and its frame once");
        assert_eq!(journal.today, None);
    }

    #[test]
    fn a_window_freezes_its_own_counts_on_top_of_the_restored_day() {
        let (_dir, path) = scope(Some("shared"));
        change(&journal_path(&path), |journal| {
            journal.today = Some(mine("2026-12-05", 60_000, &[("gte_5s", 1)]));
        }).unwrap();
        let before = at("2026-12-05T23:59:00Z");
        let after = at("2026-12-06T00:00:30Z");
        let mut first = State::open(Some(path.clone()), before);
        let mut second = State::open(Some(path.clone()), before);
        // One window draws a frame and sits half a minute more; the other has nothing new.
        let (started, seen) = frame(120);
        first.observe(at("2026-12-05T23:59:30Z"), true, started, seen);
        first.since = None;
        second.since = None;
        first.tick(after, true);
        second.tick(after, true);

        let journal = read(&journal_path(&path));
        assert_eq!(journal.pending.len(), 1, "{journal:?}");
        let day = &journal.pending[0];
        assert_eq!(day.visible_ms, 90_000, "the restored minute plus this window's half minute");
        assert_eq!(day.frames.get("gte_5s"), Some(&1), "the restored frame is counted once");
        assert_eq!(day.frames.get("100ms_to_250ms"), Some(&1), "the frame this window drew is kept");
    }
}
