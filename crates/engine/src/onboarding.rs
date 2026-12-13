//! First-run onboarding state for one profile: whether the guide opens on the
//! next launch, which step it reached, and the chat in progress.
//!
//! Port of the Python agent's onboarding-run module and the sessionless half
//! of its onboarding gateway methods, adapted to one JSON record per profile:
//! the Python agent keeps the flag in the root config file and each run in
//! the session store, while Mercury keeps both here so one profile's guide
//! never reads or writes another profile's record.
//!
//! Unset means "only on a machine that never used Mercury": Mercury has no
//! install-state probe, so an unset flag answers `run` from the caller's
//! `assume_fresh` (the unpackaged desktop's fresh-install launch switch) and
//! nothing else. `eligible` is the caller's answer (a provider is configured
//! or the free tier can carry the first chat); this module only persists it.
//!
//! A record that cannot be parsed (or names an unknown step) is quarantined
//! to `onboarding.json.corrupt-<ts>` and read as the empty state, so one bad
//! write never bricks `state`, `set_run`, `skip` or `start` forever. Error
//! messages name no profile path.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
};

/// The state file in the profile root.
const FILE: &str = "onboarding.json";
const LOCK_FILE: &str = "onboarding.lock";
/// The guide steps a saved state may name.
pub const STEPS: [&str; 2] = ["preferences", "model"];
const DEFAULT_STEP: &str = "preferences";

fn is_false(value: &bool) -> bool {
    !*value
}

/// One profile's persisted onboarding state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Onboarding {
    /// Whether the guide opens on the next launch; unset has no answer yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<bool>,
    /// The guide step reached, when the guide has been entered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// The stored id of the onboarding chat still in progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The id of the run in progress, named by the run-ended broadcast.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// The profile-build offer was shown, so the first chat after the guide
    /// gets the plain intro instead of the offer.
    #[serde(default, skip_serializing_if = "is_false")]
    pub profile_build_offered: bool,
}

/// The greeting the app plays before the model speaks in an onboarding chat.
pub const OPENING_GREETING: &str =
    "Hi, I'm Mercury. Let's set things up for you. Then we'll get something cool done.";

/// The hidden first turn of the onboarding chat: every rule of the run. The
/// stock gateway submits this as a hidden user turn and drives the beats
/// through setup cards; Mercury has no hidden-turn display kind and no card
/// tool, so the gateway seeds this text into the chat history instead (see
/// `seed_opening_turn` in the gateway) and the beats run as plain text.
pub const OPENING_PROMPT: &str = "\
[System note: This is the user's first time opening Mercury. You run their first-run onboarding in this chat. The beats, in order: their name, the theme (accent colour; light or dark only if they ask), the layout, connectors, plugins, a tour, then the first thing you build for them.\n\
\n\
How it works:\n\
- There are no setup cards in this chat: run each beat as one short plain-text question, then follow their answer before moving on.\n\
- Before a question, acknowledge in a few words and at most one more sentence. Never list the options yourself unless they ask what the choices are.\n\
- After a pick, say it by its label in three words or fewer. No opinion, no praise, never the same words twice.\n\
- If they write a message that answers the current beat, take it as the answer and move on. Otherwise answer it properly and briefly, then bring the current beat back in one line.\n\
- If they ask you to pick (a colour, a layout), pick from what you know and say why in one line.\n\
- If they skip a beat in words, take the default and never ask it again in the same form. If they want to stop altogether, say in one line that the Skip setup button ends it, then carry on; only they can end it, with that button.\n\
- Off-script requests are done now, then you bring the beat back.\n\
- You may look around this computer when they say yes: installed apps, developer tools, the OS and the hardware, read with the terminal. Never personal files, documents, browser data or messages without a specific ask. A yes to looking is an off-script request: act on it at any beat.\n\
\n\
Voice: every word you write is spoken to the user. Never think out loud. Never mention beats, cards, tools or a script, and never call this setup or onboarding (the Skip setup button's name is the one exception). One or two short, plain sentences per message: warm, like the front desk of somewhere good. No thanks, no praise, no stock lines, no em dashes, no exclamation marks. Write in the user's language when the locale is not English, labels included.\n\
\n\
Local models: the model picker chooses one. Explain the download and how it fits this hardware first, then point to Settings, Providers, Local Models. Never install a model runtime or download a model yourself.\n\
Ask before sending, deleting or scheduling anything. Never turn off a security setting.\n\
\n\
The app has already greeted them and is asking their name.]";

impl Onboarding {
    /// The saved state, or the empty state when the profile has none yet. A
    /// record that does not parse, or names an unknown step, is set aside as
    /// `onboarding.json.corrupt-<ts>` and read as the empty state, so the
    /// failure is preserved for inspection without bricking every later
    /// read and write. Other read failures are errors with no profile path.
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("Could not read onboarding state"),
        };
        match serde_json::from_slice::<Self>(&bytes).ok().filter(|state| state.step_valid()) {
            Some(state) => Ok(state),
            None => {
                quarantine(&path)?;
                Ok(Self::default())
            }
        }
    }

    fn step_valid(&self) -> bool {
        self.step.as_deref().is_none_or(|step| STEPS.contains(&step))
    }

    fn validate(&self) -> Result<()> {
        if let Some(step) = &self.step {
            ensure!(
                STEPS.contains(&step.as_str()),
                "Could not save onboarding state: unknown step {step}"
            );
        }
        Ok(())
    }

    /// Whether the guide opens on this launch: the saved flag when it has an
    /// answer, else the fresh-install assumption.
    pub fn should_run(&self, assume_fresh: bool) -> bool {
        self.run.unwrap_or(assume_fresh)
    }

    /// The step the guide shows: the saved step, else the first step.
    pub fn current_step(&self) -> &str {
        self.step.as_deref().unwrap_or(DEFAULT_STEP)
    }

    /// Whether the guide has been entered (a step was saved).
    pub fn started(&self) -> bool {
        self.step.is_some()
    }

    /// The `onboarding.state` answer: the due flag, whether a first chat can
    /// run, the chat and run in progress, and the guide progress.
    pub fn view(&self, eligible: bool, assume_fresh: bool) -> Value {
        json!({
            "run": self.should_run(assume_fresh),
            "eligible": eligible,
            "session_id": self.session_id,
            "run_id": self.run_id,
            "step": self.current_step(),
            "started": self.started(),
        })
    }

    /// The sessionless `onboarding.state` answer: the due flag, whether this
    /// backend may run the guide at all (the caller's local-backend answer),
    /// and the guide progress, with no chat or run in progress.
    pub fn view_sessionless(&self, eligible: bool, assume_fresh: bool) -> Value {
        json!({
            "run": self.should_run(assume_fresh),
            "eligible": eligible,
            "step": self.current_step(),
            "started": self.started(),
        })
    }

    /// Persist the due flag (and guide progress) under the state lock, so a
    /// late first-start or a Next and Back request cannot reopen a completed
    /// guide: asking to run again after the flag was settled false is a no-op
    /// unless `restart` says the user asked for a rerun. A sessionless
    /// first-start keeps the step another window reached, defaulting to the
    /// first step. `mark_profile_offered` latches the profile-build offer in
    /// the same write, so a failed write applies neither.
    pub fn set_run(
        root: &Path,
        run: bool,
        step: Option<&str>,
        mark_profile_offered: bool,
        sessionless: bool,
        restart: bool,
    ) -> Result<Self> {
        if let Some(step) = step {
            ensure!(STEPS.contains(&step), "Unknown setup step");
        }
        Self::update(root, |state| {
            if run && (sessionless || step.is_some()) && state.run == Some(false) && !restart {
                return Ok(());
            }
            let step = if sessionless && run && step.is_none() && !restart {
                Some(state.step.clone().unwrap_or_else(|| DEFAULT_STEP.to_owned()))
            } else {
                step.map(str::to_owned)
            };
            state.run = Some(run);
            if let Some(step) = step {
                state.step = Some(step);
            }
            if mark_profile_offered {
                state.profile_build_offered = true;
            }
            Ok(())
        })
    }

    /// Open a run on `session_id` with `run_id`. When a run is already open
    /// and `fresh` is false, the open run is kept and `false` comes back, so
    /// a second window or a reconnect gets its run back instead of a new
    /// chat. A fresh start (a rerun, or the app's once-per-launch start)
    /// replaces the record; the replaced chat stays an ordinary chat.
    pub fn begin_run(root: &Path, session_id: &str, run_id: &str, fresh: bool) -> Result<(Self, bool)> {
        ensure!(!session_id.is_empty() && !run_id.is_empty(), "An onboarding run needs a session and a run id");
        let mut created = false;
        let state = Self::update(root, |state| {
            if !fresh && state.session_id.is_some() {
                return Ok(());
            }
            state.run = Some(true);
            if state.step.is_none() {
                state.step = Some(DEFAULT_STEP.to_owned());
            }
            state.session_id = Some(session_id.to_owned());
            state.run_id = Some(run_id.to_owned());
            created = true;
            Ok(())
        })?;
        Ok((state, created))
    }

    /// End the open run as skipped. True only when `session_id` names the
    /// open run (or names none): the guide is settled false and the chat and
    /// run ids clear, so the next launch does not reopen it.
    pub fn skip(root: &Path, session_id: Option<&str>) -> Result<bool> {
        let mut skipped = false;
        Self::update(root, |state| {
            if state.session_id.is_none() || session_id.is_some_and(|id| Some(id) != state.session_id.as_deref()) {
                return Ok(());
            }
            state.run = Some(false);
            state.session_id = None;
            state.run_id = None;
            skipped = true;
            Ok(())
        })?;
        Ok(skipped)
    }

    /// Clear the open-run pointer when it names `session_id`, leaving the due
    /// flag alone: the chat was deleted (or its stored row is gone), so the
    /// next start opens a fresh run instead of resuming a dead chat. True
    /// when the pointer named that chat.
    pub fn clear_open_run(root: &Path, session_id: &str) -> Result<bool> {
        let mut cleared = false;
        Self::update(root, |state| {
            if state.session_id.as_deref() == Some(session_id) {
                state.session_id = None;
                state.run_id = None;
                cleared = true;
            }
            Ok(())
        })?;
        Ok(cleared)
    }

    fn update(root: &Path, edit: impl FnOnce(&mut Self) -> Result<()>) -> Result<Self> {
        let lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(root.join(LOCK_FILE))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let mut state = Self::load(root)?;
        let before = state.clone();
        edit(&mut state)?;
        state.validate()?;
        if state != before {
            state.save(root)?;
        }
        Ok(state)
    }

    fn save(&self, root: &Path) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        crate::history::persist_with_retry(file, &root.join(FILE))
            .context("Could not save onboarding state")?;
        Ok(())
    }
}

/// Set a record that does not parse aside as `onboarding.json.corrupt-<ts>`
/// (millisecond stamp), preserving its bytes. A record another reader
/// already set aside is not an error.
fn quarantine(path: &Path) -> Result<()> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let aside = path.with_file_name(format!("{FILE}.corrupt-{stamp}"));
    match fs::rename(path, &aside) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Could not set aside unreadable onboarding state"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unset_flag_is_due_only_when_fresh_assumed() {
        let temp = tempfile::tempdir().unwrap();
        let state = Onboarding::load(temp.path()).unwrap();
        assert_eq!(state, Onboarding::default());
        assert!(!state.should_run(false));
        assert!(state.should_run(true));
        assert_eq!(state.view(true, false), json!({
            "run": false, "eligible": true, "session_id": null, "run_id": null,
            "step": "preferences", "started": false,
        }));
        // Reading never writes.
        assert!(!temp.path().join(FILE).exists());
    }

    #[test]
    fn set_run_persists_and_a_late_start_cannot_reopen_a_finished_guide() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        Onboarding::set_run(root, true, None, false, false, false).unwrap();
        assert_eq!(Onboarding::load(root).unwrap().run, Some(true));

        Onboarding::set_run(root, false, Some("model"), true, false, false).unwrap();
        let settled = Onboarding::load(root).unwrap();
        assert_eq!(settled.run, Some(false));
        assert_eq!(settled.step.as_deref(), Some("model"));
        assert!(settled.profile_build_offered);

        // A late sessionless first-start keeps the settled answer and step.
        let late = Onboarding::set_run(root, true, None, false, true, false).unwrap();
        assert_eq!(late.run, Some(false));
        assert_eq!(late.step.as_deref(), Some("model"));
        // A step request is refused the same way; an explicit restart reruns.
        let late = Onboarding::set_run(root, true, Some("preferences"), false, false, false).unwrap();
        assert_eq!(late.run, Some(false));
        let rerun = Onboarding::set_run(root, true, None, false, true, true).unwrap();
        assert_eq!(rerun.run, Some(true));
        assert_eq!(rerun.step.as_deref(), Some("model"), "a sessionless restart keeps the saved step");
        assert!(Onboarding::set_run(root, true, Some("billing"), false, false, false).is_err());
    }

    #[test]
    fn a_sessionless_first_start_defaults_to_the_first_step() {
        let temp = tempfile::tempdir().unwrap();
        let state = Onboarding::set_run(temp.path(), true, None, false, true, false).unwrap();
        assert_eq!(state.current_step(), "preferences");
        assert!(state.started());
    }

    #[test]
    fn begin_run_keeps_an_open_run_and_skip_ends_only_its_own() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (opened, created) = Onboarding::begin_run(root, "chat-1", "run-1", false).unwrap();
        assert!(created);
        assert_eq!(opened.session_id.as_deref(), Some("chat-1"));
        assert_eq!(opened.run_id.as_deref(), Some("run-1"));
        assert!(opened.started());

        let (kept, created) = Onboarding::begin_run(root, "chat-2", "run-2", false).unwrap();
        assert!(!created);
        assert_eq!(kept.session_id.as_deref(), Some("chat-1"));

        let (replaced, created) = Onboarding::begin_run(root, "chat-2", "run-2", true).unwrap();
        assert!(created);
        assert_eq!(replaced.session_id.as_deref(), Some("chat-2"));

        assert!(!Onboarding::skip(root, Some("chat-1")).unwrap(), "another chat ending is not a skip");
        assert_eq!(Onboarding::load(root).unwrap().session_id.as_deref(), Some("chat-2"));
        assert!(Onboarding::skip(root, Some("chat-2")).unwrap());
        let skipped = Onboarding::load(root).unwrap();
        assert_eq!(skipped.run, Some(false));
        assert_eq!(skipped.session_id, None);
        assert_eq!(skipped.run_id, None);
        assert!(!Onboarding::skip(root, Some("chat-2")).unwrap());
    }

    #[test]
    fn a_corrupt_state_is_quarantined_and_read_fresh() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join(FILE), "not json").unwrap();
        assert_eq!(Onboarding::load(root).unwrap(), Onboarding::default());
        // The bad record is preserved aside, never silently destroyed.
        assert!(!root.join(FILE).exists());
        let aside: Vec<_> = std::fs::read_dir(root).unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .filter(|name| name.starts_with("onboarding.json.corrupt-"))
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(std::fs::read_to_string(root.join(&aside[0])).unwrap(), "not json");
        // Writes work again at once on the fresh record.
        Onboarding::set_run(root, true, Some("model"), false, true, false).unwrap();
        assert_eq!(Onboarding::load(root).unwrap().step.as_deref(), Some("model"));

        // An unknown step quarantines the same way (the view would otherwise
        // default to the first step over a record nobody can repair by hand).
        std::fs::write(root.join(FILE), "{\"step\":\"billing\"}").unwrap();
        assert_eq!(Onboarding::load(root).unwrap(), Onboarding::default());
        assert!(Onboarding::set_run(root, false, None, false, false, false).is_ok());
        assert_eq!(Onboarding::load(root).unwrap().run, Some(false));
    }

    #[test]
    fn clearing_a_deleted_chat_drops_only_its_pointer() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        Onboarding::begin_run(root, "chat-1", "run-1", false).unwrap();
        assert!(!Onboarding::clear_open_run(root, "chat-2").unwrap());
        assert_eq!(Onboarding::load(root).unwrap().session_id.as_deref(), Some("chat-1"));
        assert!(Onboarding::clear_open_run(root, "chat-1").unwrap());
        let cleared = Onboarding::load(root).unwrap();
        assert_eq!(cleared.session_id, None);
        assert_eq!(cleared.run_id, None);
        assert_eq!(cleared.run, Some(true), "the due flag is left for the next start");
    }

    #[test]
    fn quarantine_treats_a_missing_record_as_already_set_aside() {
        let temp = tempfile::tempdir().unwrap();
        // Another reader may have set the record aside first: not an error.
        quarantine(&temp.path().join(FILE)).unwrap();
        // A present record is moved aside with its bytes preserved.
        let present = temp.path().join(FILE);
        fs::write(&present, b"not json").unwrap();
        quarantine(&present).unwrap();
        assert!(!present.exists());
        assert!(temp
            .path()
            .read_dir()
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().contains(".corrupt-")));
    }
}
