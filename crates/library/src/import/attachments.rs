use super::*;
use cap_std::{ambient_authority, fs::Dir};
use mercury_engine::{Attachment, MAX_ATTACHMENTS, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_TOTAL_BYTES};
use std::path::Component;

pub(super) fn read(root: &Path, relative: &str) -> Result<Vec<u8>> {
    let path = Path::new(relative);
    ensure!(
        path.starts_with("attachments") && path.components().all(|part| matches!(part, Component::Normal(_))),
        "The attachment is outside the source attachment folder"
    );
    let profile = Dir::open_ambient_dir(root, ambient_authority())?;
    ensure!(
        profile.canonicalize(path)? == path && profile.symlink_metadata(path)?.is_file(),
        "Choose a regular file inside the source attachment folder"
    );
    let file = profile.open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file() && metadata.len() <= MAX_ATTACHMENT_BYTES, "The attachment exceeds the native file limit");
    let name = path.file_name().and_then(|name| name.to_str()).context("Invalid attachment filename")?;
    Attachment::read_validated(name, file)
}

pub(super) fn capture(
    root: &Path,
    directory: &Path,
    history: &mut mercury_engine::History,
    plan: &BTreeMap<String, String>,
    warnings: &mut Vec<String>,
) -> Result<HashSet<String>> {
    let mut captured = HashMap::<String, (Attachment, usize)>::new();
    for turn in &mut history.turns {
        let mut seen = HashSet::new();
        let mut remaining = MAX_ATTACHMENT_TOTAL_BYTES;
        for relative in source_paths(&turn.prompt) {
            if !seen.insert(relative.clone()) { continue; }
            let file_name = Path::new(&relative).file_name().and_then(|name| name.to_str())
                .unwrap_or("source attachment").to_owned();
            let at_capacity = || format!("Attach {file_name} manually to a new turn to stay within the file limits.");
            if turn.attachments.len() >= MAX_ATTACHMENTS {
                warnings.push(at_capacity());
                continue;
            }
            let (attachment, size) = match captured.entry(relative) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let Some(expected) = plan.get(entry.key()) else {
                        warnings.push(format!("Recover {file_name} from the source profile and attach it to a new turn."));
                        continue;
                    };
                    let data = read(root, entry.key()).with_context(|| {
                        format!("Could not copy reviewed attachment {file_name}. Restore it and retry the import")
                    })?;
                    ensure!(
                        crate::native_backup::sha256(&data) == *expected,
                        "Reviewed attachment {file_name} changed during import. Review the new preview before importing"
                    );
                    if data.len() > remaining {
                        warnings.push(at_capacity());
                        continue;
                    }
                    let stored = Attachment::capture_bytes(directory, file_name.clone(), &data)?;
                    entry.insert((stored, data.len()))
                }
            };
            if *size > remaining {
                warnings.push(at_capacity());
                continue;
            }
            turn.attachments.push(attachment.clone());
            remaining -= *size;
        }
    }
    Ok(captured.into_keys().collect())
}

fn source_paths(prompt: &str) -> impl Iterator<Item = String> {
    mercury_engine::references::parse(prompt).into_iter()
        .filter(|reference| reference.kind == "file")
        .map(|reference| reference.value.trim_matches(['"', '\'', '`']).replace('\\', "/"))
        .filter(|path| path.starts_with("attachments/"))
}

pub(super) fn already_captured(directory: &Path, plan: &BTreeMap<String, String>) -> Result<HashSet<String>> {
    if plan.is_empty() { return Ok(HashSet::new()); }
    let (history, _) = mercury_engine::read_conversation(directory)?;
    let mut captured = HashSet::new();
    for turn in history.turns {
        for path in source_paths(&turn.prompt) {
            if captured.contains(&path) { continue; }
            let Some(digest) = plan.get(&path) else { continue };
            let Some(name) = Path::new(&path).file_name().and_then(|name| name.to_str()) else { continue };
            if turn.attachments.iter().any(|attachment| {
                attachment.name == name && attachment.data(directory).is_ok_and(|data| crate::native_backup::sha256(&data) == *digest)
            }) {
                captured.insert(path);
            }
        }
    }
    Ok(captured)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_backup::sha256;
    use mercury_engine::{History, Status, Turn};

    fn turn(prompt: impl Into<String>) -> Turn {
        Turn {
            prompt: prompt.into(), status: Status::Complete, model: "fixture".into(),
            context: String::new(), entries: vec![], attachments: vec![], message_times: vec![],
        }
    }

    #[test]
    fn both_new_and_cached_attachments_follow_the_turn_budget() {
        let source = tempfile::tempdir().unwrap();
        let native = tempfile::tempdir().unwrap();
        fs::create_dir(source.path().join("attachments")).unwrap();
        let notes = b"cached";
        let image_cap = MAX_ATTACHMENT_BYTES as usize;
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(image_cap, 0);
        let second_size = MAX_ATTACHMENT_TOTAL_BYTES - image_cap - notes.len();
        let plan = [
            ("attachments/cached.txt", notes.as_slice()),
            ("attachments/first.png", png.as_slice()),
            ("attachments/second.png", &png[..second_size]),
            ("attachments/extra.txt", b"x".as_slice()),
            ("attachments/uncached.txt", b"fresh!".as_slice()),
            ("attachments/over-limit.txt", b"too long".as_slice()),
        ].into_iter().map(|(path, bytes)| {
            fs::write(source.path().join(path), bytes).unwrap();
            (path.to_owned(), sha256(bytes))
        }).collect();

        let images = "@file:attachments/first.png @file:attachments/second.png";
        let mut history = History::default();
        history.turns = vec![
            turn("@file:attachments/cached.txt"),
            turn(format!("{images} @file:attachments/cached.txt")),
            turn(format!("{images} @file:attachments/extra.txt @file:attachments/cached.txt")),
            turn(format!("{images} @file:attachments/uncached.txt")),
            turn(format!("{images} @file:attachments/over-limit.txt")),
        ];
        let mut warnings = vec![];
        let copied = capture(source.path(), native.path(), &mut history, &plan, &mut warnings).unwrap();

        let exact = &history.turns[1].attachments;
        assert_eq!(exact.len(), 3);
        assert_eq!(exact[2].name, "cached.txt");
        let over = &history.turns[2].attachments;
        assert_eq!(over.len(), 3);
        assert_eq!(over[2].name, "extra.txt");
        let fresh = &history.turns[3].attachments;
        assert_eq!(fresh.len(), 3);
        assert_eq!(fresh[2].name, "uncached.txt");
        assert_eq!(history.turns[4].attachments.len(), 2);
        assert!(!copied.contains("attachments/over-limit.txt"));
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("cached.txt"));
        assert!(warnings[1].contains("over-limit.txt"));
    }

    #[test]
    fn a_captured_attachment_needs_the_reviewed_name_and_contents() {
        let directory = tempfile::tempdir().unwrap();
        let plan = BTreeMap::from([
            ("attachments/report.txt".into(), sha256(b"report")),
            ("attachments/notes.txt".into(), sha256(b"notes")),
            ("attachments/ready.txt".into(), sha256(b"ready")),
        ]);
        let mut saved = turn("@file:attachments/report.txt @file:attachments/notes.txt @file:attachments/ready.txt");
        saved.attachments = [
            ("other.txt", b"report".as_slice()),
            ("notes.txt", b"changed".as_slice()),
            ("ready.txt", b"ready".as_slice()),
        ].into_iter().map(|(name, data)| {
            Attachment::capture_bytes(directory.path(), name.into(), data).unwrap()
        }).collect();
        let mut history = History::default();
        history.turns.push(saved);
        mercury_engine::create_conversation(directory.path(), &history).unwrap();

        assert_eq!(
            already_captured(directory.path(), &plan).unwrap(),
            HashSet::from(["attachments/ready.txt".into()]),
        );
    }
}
