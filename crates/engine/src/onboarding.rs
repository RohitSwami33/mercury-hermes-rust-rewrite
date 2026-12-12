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

impl Onboarding {
    /// The saved state, or the empty state when the profile has none yet. A
    /// state that cannot be read is an error, never a silent reset.
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(FILE);
        let state: Self = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("Could not read onboarding state {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(error).with_context(|| format!("Could not read onboarding state {}", path.display())),
        };
        state.validate(&path)?;
        Ok(state)
    }

    fn validate(&self, path: &Path) -> Result<()> {
        if let Some(step) = &self.step {
            ensure!(
                STEPS.contains(&step.as_str()),
                "Could not read onboarding state {}: unknown step {step}",
                path.display()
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

    fn update(root: &Path, edit: impl FnOnce(&mut Self) -> Result<()>) -> Result<Self> {
        let lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(root.join(LOCK_FILE))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let mut state = Self::load(root)?;
        let before = state.clone();
        edit(&mut state)?;
        state.validate(&root.join(FILE))?;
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
    fn an_unreadable_state_is_reported_not_reset() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(FILE), "not json").unwrap();
        assert!(Onboarding::load(temp.path()).is_err());
        std::fs::write(temp.path().join(FILE), "{\"step\":\"billing\"}").unwrap();
        assert!(Onboarding::load(temp.path()).is_err());
    }
}
