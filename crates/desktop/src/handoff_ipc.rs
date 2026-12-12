//! Local delivery of protocol links to the first running desktop process.
use fs2::FileExt;
use std::{fs::{self, File, OpenOptions}, io::Write, path::Path};

pub(super) struct HandoffLock(File);

impl Drop for HandoffLock {
    fn drop(&mut self) {
        // A duplicate descriptor can keep the file open after this guard is dropped.
        let _ = FileExt::unlock(&self.0);
    }
}

pub(super) fn acquire(root: &Path) -> Option<HandoffLock> {
    fs::create_dir_all(root).ok()?;
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(root.join("mercury-handoff.lock")).ok()?;
    file.try_lock_exclusive().ok()?;
    Some(HandoffLock(file))
}

pub(super) const LAUNCH: &str = "mercury://launch";

/// Only the authority identifies a launch request. Never forward its path or query.
pub(super) fn canonical_link(uri: &str) -> Option<&str> {
    if let Some((scheme, rest)) = uri.split_once("://")
        && scheme.eq_ignore_ascii_case("mercury")
        && rest.split(['/', '?', '#']).next()?.eq_ignore_ascii_case("launch")
    {
        return Some(LAUNCH);
    }
    (uri.len() <= 4096 && uri.starts_with("mercury://gateway-sign-in?")).then_some(uri)
}

pub(super) fn argument_link(args: impl Iterator<Item = String>) -> Option<String> {
    let mut sign_in = None;
    for arg in args {
        match canonical_link(&arg) {
            Some(LAUNCH) => return Some(LAUNCH.to_owned()),
            Some(_) if sign_in.is_none() => sign_in = Some(arg),
            _ => {}
        }
    }
    sign_in
}

/// The browser sign-in link this launch was opened with. A launch request outranks it.
pub(super) fn sign_in_argument(args: impl Iterator<Item = String>) -> String {
    argument_link(args).filter(|link| link != LAUNCH).unwrap_or_default()
}

pub(super) fn send(root: &Path, uri: &str) -> Result<(), String> {
    let uri = canonical_link(uri).ok_or("Invalid Mercury link.")?;
    let queue = root.join("mercury-handoffs");
    fs::create_dir_all(&queue).map_err(|e| e.to_string())?;
    let id = uuid::Uuid::new_v4();
    let temporary = queue.join(format!("{id}.tmp"));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary).map_err(|e| e.to_string())?;
    file.write_all(uri.as_bytes()).map_err(|e| e.to_string())?;
    drop(file);
    fs::rename(temporary, queue.join(format!("{id}.uri"))).map_err(|e| e.to_string())
}

pub(super) fn receive(root: &Path) -> Option<String> {
    let queue = root.join("mercury-handoffs");
    for entry in fs::read_dir(queue).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("uri") { continue; }
        let value = fs::read_to_string(&path).ok();
        let _ = fs::remove_file(path);
        if let Some(link) = value.as_deref().and_then(canonical_link) { return Some(link.to_owned()); }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_first_sign_in_link_is_kept_unless_a_launch_request_comes_too() {
        let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>().into_iter();
        let first = "mercury://gateway-sign-in?request=first";
        let second = "mercury://gateway-sign-in?request=second";
        assert_eq!(argument_link(args(&["mercury", first, second])).as_deref(), Some(first));
        assert_eq!(sign_in_argument(args(&["mercury", first, second])), first);
        assert_eq!(sign_in_argument(args(&["mercury", first, LAUNCH])), "");
        assert_eq!(sign_in_argument(args(&["mercury"])), "");
    }

    #[test]
    fn launch_handoffs_discard_everything_after_the_host() {
        let profile = tempfile::tempdir().unwrap();
        assert_eq!(argument_link(["mercury://gateway-sign-in?request=existing", "mercury://launch/?ignored"].map(str::to_owned).into_iter()).as_deref(), Some(LAUNCH));
        for uri in [LAUNCH, "mercury://launch/", "MERCURY://LAUNCH?route=chat", "mercury://launch/%#settings"] {
            send(profile.path(), uri).unwrap();
            assert_eq!(receive(profile.path()).as_deref(), Some(LAUNCH));
            assert!(receive(profile.path()).is_none());
        }
        for uri in ["mercury://launcher", "mercury://open/launch", "other://launch", "mercury://launch@example.com"] {
            assert!(send(profile.path(), uri).is_err());
        }
    }

    #[tokio::test]
    async fn launch_restores_the_existing_window_after_boot_without_changing_the_chat() {
        use crate::{Mercury, Message, Screen};
        use iced::futures::StreamExt;
        if !crate::interaction_tests::in_isolated_profile() { return; }
        let (mut app, _) = Mercury::new();
        app.screen = Screen::Starmap;
        let root = app.library.as_ref().unwrap().root().to_owned();
        let main = app.webview.window.unwrap();
        send(&root, "mercury://launch/%?chat=new").unwrap();
        assert!(iced_runtime::task::into_stream(app.update_inner(Message::HandoffTick)).is_none());
        let _ = app.update(Message::WindowId(Some(main)));
        let _ = app.update(Message::WindowId(Some(iced::window::Id::unique())));
        send(&root, "mercury://launch/another/chat").unwrap();
        let mut actions = iced_runtime::task::into_stream(app.update_inner(Message::HandoffTick)).unwrap();
        let (mut restored, mut focused) = (false, false);
        while let Some(iced_runtime::Action::Window(action)) = actions.next().await {
            match action {
                iced_runtime::window::Action::Minimize(id, false) if id == main => restored = true,
                iced_runtime::window::Action::GainFocus(id) if id == main => focused = true,
                _ => {}
            }
        }
        assert!(restored && focused);
        assert_eq!(app.screen, Screen::Starmap);
    }

    #[test]
    fn running_instance_receives_link_once() {
        let root = tempfile::tempdir().unwrap();
        let guard = acquire(root.path()).unwrap();
        assert!(acquire(root.path()).is_none());
        let link = "mercury://gateway-sign-in?gateway=https%3A%2F%2Fexample.com&request=abcdefgh";
        send(root.path(), link).unwrap();
        assert_eq!(receive(root.path()).as_deref(), Some(link));
        assert!(receive(root.path()).is_none());
        let duplicate = guard.0.try_clone().unwrap();
        drop(guard);
        assert!(acquire(root.path()).is_some());
        drop(duplicate);
    }
}
