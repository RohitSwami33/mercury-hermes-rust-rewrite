//! Display only. Never use normalized paths for execution or project membership.
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

fn components(path: &str, windows: bool) -> Vec<String> {
    path.split(|c| c == '/' || windows && c == '\\')
        .filter(|part| !part.is_empty())
        .map(|part| part.nfc().collect())
        .collect()
}

pub(in crate::chat_view) struct Label {
    pub(super) project_id: Option<String>,
    pub(super) reported_project: Option<String>,
    folder: String,
    cwd: String,
}

impl Label {
    pub(super) fn display(&self, project: Option<&str>) -> (String, String) {
        let title =
            project.map_or_else(|| self.folder.clone(), |p| format!("{p} · {}", self.folder));
        (title, self.cwd.clone())
    }
}

pub(super) fn label(rows: &Value, sid: &str) -> Option<Label> {
    let workspace = &rows["workspace"];
    if workspace["session_id"] != sid {
        return None;
    }
    let cwd = workspace["cwd"].as_str().filter(|s| !s.trim().is_empty())?;
    let windows = cwd.as_bytes().get(1) == Some(&b':') || cwd.starts_with(r"\\");
    let parts = components(cwd, windows);
    let leaf = parts.last().map_or(cwd, String::as_str);
    let project_id = workspace["project_id"].as_str().map(str::to_owned);
    let project = rows["projects"].as_array()?.iter().find(|project| {
        workspace["project_id"].is_string() && project["id"] == workspace["project_id"]
    });
    let Some(project) = project else {
        return Some(Label {
            project_id,
            reported_project: None,
            folder: leaf.to_owned(),
            cwd: cwd.to_owned(),
        });
    };
    let name = project["name"].as_str()?;
    let folder = project["folders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|folder| {
            let path = folder["path"].as_str().filter(|s| !s.is_empty())?;
            let root = components(path, windows);
            let matches = root.len() <= parts.len()
                && root
                    .iter()
                    .zip(&parts)
                    .all(|(a, b)| a == b || windows && a.eq_ignore_ascii_case(b));
            if !matches
                || path.starts_with('/') != cwd.starts_with('/')
                || parts.iter().any(|p| p == "..")
            {
                return None;
            }
            let label = folder["label"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| root.last().map(String::as_str))
                .unwrap_or(path);
            let relative = &parts[root.len()..];
            let display = if relative.is_empty() {
                label.to_owned()
            } else {
                format!("{}/{}", label.trim_end_matches('/'), relative.join("/"))
            };
            let exact = cwd == path
                || cwd
                    .strip_prefix(path)
                    .is_some_and(|tail| tail.starts_with('/') || windows && tail.starts_with('\\'));
            Some(((root.len(), exact), display))
        })
        .max_by_key(|(depth, _)| *depth);
    let detail = folder.map_or_else(|| format!("↗ {leaf}"), |(_, label)| label);
    Some(Label {
        project_id,
        reported_project: Some(name.to_owned()),
        folder: detail,
        cwd: cwd.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn project_membership_and_folder_boundaries_are_independent() {
        let mut rows = json!({"workspace":{"session_id":"s","project_id":"p"},"projects":[
            {"id":"other","name":"Other","folders":[{"path":"/repo-old"}]},
            {"id":"p","name":"Project","folders":[{"path":"/repo/docs","label":"Manual"},
                {"path":"/repo","is_primary":true},{"path":"/caf\u{e9}","label":"Notes"}]}
        ]});
        for (cwd, detail) in [
            ("/repo", "repo"),
            ("/repo/docs/src", "Manual/src"),
            ("/repo-old", "↗ repo-old"),
            ("/REPO", "↗ REPO"),
            ("/cafe\u{301}/draft", "Notes/draft"),
            ("/repo/../outside", "↗ outside"),
        ] {
            rows["workspace"]["cwd"] = json!(cwd);
            assert_eq!(
                label(&rows, "s").unwrap().display(Some("Renamed")),
                (format!("Renamed · {detail}"), cwd.to_owned())
            );
            assert!(label(&rows, "stale").is_none());
        }
    }

    #[test]
    fn exact_spelling_breaks_a_tie_and_filesystem_root_has_one_slash() {
        let mut rows = json!({"workspace":{"session_id":"s","project_id":"p","cwd":"/caf\u{e9}/doc"},
            "projects":[{"id":"p","name":"Chat","folders":[
                {"path":"/"},{"path":"/caf\u{e9}","label":"A"},{"path":"/cafe\u{301}","label":"B"}]}]});
        assert_eq!(label(&rows, "s").unwrap().folder, "A/doc");
        rows["workspace"]["cwd"] = json!("/child");
        assert_eq!(label(&rows, "s").unwrap().folder, "/child");
    }

    #[test]
    fn windows_folder_ties_prefer_the_exact_component_boundary() {
        let rows = json!({"workspace":{"session_id":"s","project_id":"p","cwd":r"C:\repo\notes"},
            "projects":[{"id":"p","name":"Chat","folders":[
                {"path":r"C:\repo","label":"Exact"},{"path":r"C:\repo\","label":"Trailing"}]}]});
        assert_eq!(label(&rows, "s").unwrap().folder, "Exact/notes");
    }

    #[test]
    fn host_path_style_is_independent_of_the_display_machine() {
        let mut rows = json!({"workspace":{"session_id":"s","project_id":"p","cwd":r"C:\repo\notes"},
            "projects":[{"id":"p","name":"Chat","folders":[{"path":"c:/Repo","label":"Docs"}]}]});
        assert_eq!(
            label(&rows, "s").unwrap().display(Some("Chat")).0,
            "Chat · Docs/notes"
        );
        rows["workspace"]["cwd"] = json!(r"D:\repo\notes");
        assert_eq!(label(&rows, "s").unwrap().folder, "↗ notes");
    }
}
