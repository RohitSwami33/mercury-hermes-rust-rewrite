//! Optional scripted conversation. Only the profile's plugin data is mutable.
use serde::{Deserialize, Serialize};
use std::{fs, io::{self, Write}, path::Path};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    #[default]
    Welcome,
    Files,
    Chat,
    Try,
    Done,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guide {
    step: Step,
    enabled: bool,
    revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action { Start, Files, Chat, Next, Finish, Skip }

pub struct Line {
    pub text: &'static str,
    pub replies: &'static [(&'static str, Action)],
}

const DIR: &str = "plugin-data/onboarding";
const FILE: &str = "progress.json";

impl Guide {
    pub fn load(root: &Path) -> io::Result<Self> {
        match fs::read(root.join(DIR).join(FILE)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn start_label(&self) -> &'static str {
        match self.step {
            Step::Welcome => "Start guide",
            Step::Done => "Replay guide",
            _ => "Resume guide",
        }
    }

    pub fn line(&self) -> Option<Line> {
        if !self.enabled { return None; }
        let (text, replies): (_, &'static [_]) = match self.step {
            Step::Welcome => ("What would you like to try first?", &[("Ask a question", Action::Chat), ("Work with a file", Action::Files)]),
            Step::Files => ("Use the attachment button beside the composer. Pick a file and describe the change you want.", &[("I found it", Action::Next)]),
            Step::Chat => ("Choose a model in the composer. Ask a question and describe the answer you need.", &[("I chose a model", Action::Next)]),
            Step::Try => ("Send your first prompt whenever you like. Your chat stays here when you leave the guide.", &[("Finish guide", Action::Finish)]),
            Step::Done => return None,
        };
        Some(Line { text, replies })
    }

    fn advance(mut self, action: Action) -> io::Result<Self> {
        if action == Action::Start {
            if self.step == Step::Done { self.step = Step::Welcome; }
            self.enabled = true;
        } else if self.enabled && action == Action::Skip {
            self.enabled = false;
        } else {
            let line = self.line().ok_or_else(|| io::Error::other("Guide is inactive"))?;
            if !line.replies.iter().any(|(_, choice)| *choice == action) {
                return Err(io::Error::other("That guide step is no longer active"));
            }
            self.step = match action {
                Action::Chat => Step::Chat,
                Action::Files => Step::Files,
                Action::Next => Step::Try,
                Action::Finish => Step::Done,
                _ => unreachable!(),
            };
            self.enabled = self.step != Step::Done;
        }
        self.revision = self.revision.checked_add(1).ok_or_else(|| io::Error::other("Invalid guide revision"))?;
        Ok(self)
    }

    /// Serialize changes across Desktop windows. A delayed answer reloads the
    /// current step instead of changing the meaning of the selected reply.
    pub fn apply(self, root: &Path, action: Action) -> io::Result<Self> {
        let dir = root.join(DIR);
        fs::create_dir_all(&dir)?;
        let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("progress.lock"))?;
        lock.lock()?;
        let current = Self::load(root)?;
        if self != current { return Ok(current); }
        let next = current.advance(action)?;
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(&mut file, &next)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(dir.join(FILE))?;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_resume_reopen_and_replay_are_profile_local() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path();
        let off = Guide::load(profile).unwrap();
        assert!(off.line().is_none() && !profile.join(DIR).exists());
        assert_eq!(off.start_label(), "Start guide");
        let start = off.apply(profile, Action::Start).unwrap();
        assert_eq!(start.advance(Action::Chat).unwrap().step, Step::Chat);
        let chosen = start.apply(profile, Action::Files).unwrap();
        assert_eq!(start.apply(profile, Action::Chat).unwrap(), chosen);
        let paused = chosen.apply(profile, Action::Skip).unwrap();
        assert!(paused.line().is_none());
        assert_eq!(paused.start_label(), "Resume guide");
        assert_eq!(Guide::load(profile).unwrap(), paused);
        let resumed = paused.apply(profile, Action::Start).unwrap();
        assert_eq!(resumed.line().unwrap().text, chosen.line().unwrap().text);
        let done = resumed.apply(profile, Action::Next).unwrap().apply(profile, Action::Finish).unwrap();
        assert!(done.line().is_none());
        assert_eq!(done.start_label(), "Replay guide");
        assert_eq!(Guide::load(&profile.join("other")).unwrap(), off);
        assert_eq!(done.apply(profile, Action::Start).unwrap().step, Step::Welcome);
    }

    #[test]
    fn a_progress_path_that_is_a_directory_is_not_a_new_guide() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(DIR).join(FILE)).unwrap();
        assert!(Guide::load(root.path()).is_err());
    }

    #[test]
    fn unreadable_progress_is_never_reset_and_invalid_choices_do_not_advance() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path();
        let start = Guide::default().apply(profile, Action::Start).unwrap();
        assert!(start.apply(profile, Action::Finish).is_err());
        assert_eq!(Guide::load(profile).unwrap(), start);
        let file = profile.join(DIR).join(FILE);
        fs::write(&file, b"broken").unwrap();
        assert!(start.apply(profile, Action::Skip).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"broken");
    }
}
