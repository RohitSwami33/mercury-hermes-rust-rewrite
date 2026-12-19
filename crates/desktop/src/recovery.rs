//! One recovery notice after an unexpected desktop exit.
//!
//! The first desktop process writes a running record into the profile folder and removes it
//! on every deliberate exit. A record still there at the next primary launch means the
//! previous run never got that chance (a crash or a forced kill), so it is kept as a pending
//! notice and the window shows it once it can draw one, pointing at the data folder that
//! holds the local diagnostics. A pending notice is removed only after it was shown: a
//! launch stopped before that leaves it for the next one, and a newer crash never replaces
//! it. Handoff clients, secondary windows and headless commands touch neither record.
use serde::{Deserialize, Serialize};
use std::path::Path;

const RUNNING: &str = "desktop-running.json";
const PENDING: &str = "desktop-recovery.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
    /// The process that left the record, so a report can be matched against the process list.
    pub(super) pid: u32,
    /// When that process started, as an RFC 3339 stamp.
    pub(super) started: String,
}

fn read(root: &Path, name: &str) -> Option<Record> {
    let bytes = std::fs::read(root.join(name)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write(root: &Path, name: &str, record: &Record) -> std::io::Result<()> {
    let file = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(file.as_file(), record).map_err(std::io::Error::other)?;
    file.persist(root.join(name)).map(|_| ()).map_err(|error| error.error)
}

/// Record that this primary launch is running, and return the notice a previous run left.
///
/// A record already pending is kept as it is: it belongs to the earliest exit that was never
/// shown, and a launch killed before the notice must not lose it.
pub(super) fn begin(root: &Path) -> Option<Record> {
    if std::fs::create_dir_all(root).is_err() {
        return None;
    }
    if let Some(previous) = read(root, RUNNING) {
        if read(root, PENDING).is_none() {
            let _ = write(root, PENDING, &previous);
        }
    }
    let running = Record { pid: std::process::id(), started: chrono::Utc::now().to_rfc3339() };
    let _ = write(root, RUNNING, &running);
    read(root, PENDING)
}

/// The notice reached a usable window, so no later launch shows it again.
pub(super) fn noticed(root: &Path) {
    let _ = std::fs::remove_file(root.join(PENDING));
}

/// A deliberate exit (quitting, or handing off to the installer): the next launch is normal.
pub(super) fn finished(root: &Path) {
    let _ = std::fs::remove_file(root.join(RUNNING));
}

/// What the window tells the user, naming the folder that holds the local diagnostics.
pub(super) fn notice(root: &Path) -> String {
    crate::tr_format!(
        "Mercury did not close normally last time. Local diagnostics: {}",
        "Mercury 上次未正常关闭。本地诊断信息：{}",
        "Mercury 上次未正常關閉。本機診斷資訊：{}",
        root.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn record(pid: u32, started: &str) -> Record {
        Record { pid, started: started.to_owned() }
    }

    #[test]
    fn a_clean_run_leaves_nothing_for_the_next_launch() {
        let dir = root();
        assert_eq!(begin(dir.path()), None);
        let running = read(dir.path(), RUNNING).expect("the launch records itself");
        assert_eq!(running.pid, std::process::id());
        assert!(!running.started.is_empty());
        finished(dir.path());
        assert_eq!(begin(dir.path()), None, "a deliberate exit is a normal startup");
        finished(dir.path());
    }

    #[test]
    fn an_unclean_exit_is_noticed_once() {
        let dir = root();
        begin(dir.path());
        let abandoned = read(dir.path(), RUNNING).unwrap();
        let notice = begin(dir.path()).expect("the abandoned record is a notice");
        assert_eq!(notice, abandoned);
        assert_eq!(read(dir.path(), PENDING).as_ref(), Some(&notice));
        noticed(dir.path());
        assert!(!dir.path().join(PENDING).exists(), "a shown notice is consumed");
        finished(dir.path());
        assert_eq!(begin(dir.path()), None);
        finished(dir.path());
    }

    #[test]
    fn a_launch_stopped_before_the_notice_keeps_the_original() {
        let dir = root();
        let original = record(11, "first");
        write(dir.path(), RUNNING, &original).unwrap();
        assert_eq!(begin(dir.path()), Some(original.clone()));
        // Killed before the window could show it: the next launch still owes that notice.
        assert_eq!(begin(dir.path()), Some(original), "a newer crash never replaces an unshown notice");
        assert_eq!(read(dir.path(), RUNNING).unwrap().pid, std::process::id());
    }

    #[test]
    fn an_unreadable_record_is_no_notice_and_is_replaced() {
        let dir = root();
        std::fs::write(dir.path().join(RUNNING), b"not json").unwrap();
        assert_eq!(begin(dir.path()), None);
        assert_eq!(read(dir.path(), RUNNING).unwrap().pid, std::process::id());
    }

    #[test]
    fn the_profile_folder_is_created_for_the_record() {
        let dir = root();
        let profile = dir.path().join("nested/profile");
        assert_eq!(begin(&profile), None);
        assert!(profile.join(RUNNING).exists());
        finished(&profile);
    }

    #[test]
    fn a_root_that_is_not_a_folder_is_left_alone() {
        let dir = root();
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(begin(&file), None);
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
    }

    #[test]
    fn finishing_and_noticing_remove_only_their_own_record() {
        let dir = root();
        write(dir.path(), RUNNING, &record(1, "a")).unwrap();
        write(dir.path(), PENDING, &record(2, "b")).unwrap();
        finished(dir.path());
        assert!(!dir.path().join(RUNNING).exists());
        assert!(dir.path().join(PENDING).exists());
        write(dir.path(), RUNNING, &record(1, "a")).unwrap();
        noticed(dir.path());
        assert!(!dir.path().join(PENDING).exists());
        assert!(dir.path().join(RUNNING).exists());
    }

    #[test]
    fn the_notice_names_the_folder_that_holds_the_diagnostics() {
        let text = notice(Path::new("/srv/profile"));
        assert!(text.contains("/srv/profile"), "{text}");
        assert!(text.contains("diagnostics"), "{text}");
        assert!(!text.contains("restored"), "restoration is not claimed before it finishes: {text}");
    }
}
