use std::path::Path;

const DEFAULT: usize = 60;
const MAX: usize = 1024;

/// Width of descriptions in the active profile's model-facing skill index.
pub fn description_limit(profile: &Path) -> usize {
    let configured = std::fs::read(profile.join("config.yaml"))
        .ok()
        .and_then(|bytes| serde_yaml::from_slice::<serde_yaml::Value>(&bytes).ok())
        .and_then(|settings| {
            let value = &settings["skills"]["index_desc_limit"];
            if let Some(n) = value.as_u64() {
                return Some(n.min(MAX as u64) as usize);
            }
            let raw = value.as_str()?.trim();
            let raw = raw.strip_prefix('+').unwrap_or(raw);
            if raw.is_empty() || raw.len() > 4300 || !raw.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            Some(raw.bytes().fold(0, |n: usize, digit| {
                (n * 10 + usize::from(digit - b'0')).min(MAX)
            }))
        });
    configured.unwrap_or(DEFAULT).clamp(DEFAULT, MAX)
}

pub(crate) fn clip(text: &str, limit: usize) -> String {
    let row = crate::skill_description::one_line(text);
    let text = row.as_ref();
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let head: String = text.chars().take(limit - 2).collect();
    let prefix = match head.rfind(char::is_whitespace) {
        Some(boundary) if boundary > 0 => head[..boundary]
            .trim_end_matches(|ch: char| ch.is_whitespace() || ".,;:-–—(/".contains(ch))
            .to_owned(),
        _ => text.chars().take(limit - 3).collect(),
    };
    format!("{prefix}...")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed_skills::{FileEdit, Operation, SkillAction, Store};
    use serde_json::json;

    #[test]
    fn each_profiles_index_and_authoring_limit_follow_its_current_setting() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let description = format!("{} release notes", "é".repeat(54));
        let list = || {
            crate::merge_skills(
                root,
                "skills_list",
                &json!({}),
                Ok(json!({
                    "skills":[{"id":"notes","description":description}]
                })),
            )
            .unwrap()["skills"][0]["description"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let propose = || {
            Store::new(root).propose(vec![Operation {
                name: "example".into(),
                action: SkillAction::Create,
                expected_revision: None,
                files: vec![FileEdit::Put {
                    path: "SKILL.md".into(),
                    content: format!(
                        "---\nname: example\ndescription: {description}\n---\nRead the notes."
                    ),
                }],
            }])
        };
        assert_eq!(list(), format!("{}...", "é".repeat(54)));
        assert!(propose().is_err());
        std::fs::write(
            root.join("config.yaml"),
            "skills:\n  index_desc_limit: '80'",
        )
        .unwrap();
        assert_eq!(list(), description);
        assert!(propose().is_ok());
        let other = tempfile::tempdir().unwrap();
        assert_eq!(description_limit(other.path()), 60);
        for (raw, expected) in [
            ("true", 60),
            ("3.5", 60),
            ("-1", 60),
            ("'²'", 60),
            ("null", 60),
            ("22", 60),
            ("5000", 1024),
        ] {
            std::fs::write(
                root.join("config.yaml"),
                format!("skills:\n  index_desc_limit: {raw}"),
            )
            .unwrap();
            assert_eq!(description_limit(root), expected);
        }
        assert_eq!(
            clip(&"界".repeat(80), 60),
            format!("{}...", "界".repeat(57))
        );
    }

    #[test]
    fn quoted_limits_are_read_as_decimal_numbers_of_bounded_length() {
        let profile = tempfile::tempdir().unwrap();
        let limit = "9".repeat(4300);
        let oversized = "9".repeat(4301);
        for (raw, expected) in [
            ("'+100'", 100),
            ("'0100'", 100),
            (limit.as_str(), 1024),
            (oversized.as_str(), 60),
        ] {
            std::fs::write(
                profile.path().join("config.yaml"),
                format!("skills:\n  index_desc_limit: '{}'", raw.trim_matches('\'')),
            )
            .unwrap();
            assert_eq!(description_limit(profile.path()), expected, "{raw}");
        }
    }

    #[test]
    fn clipping_stops_at_a_word_and_drops_its_trailing_punctuation() {
        assert_eq!(clip("aaaa bbbb cccc", 10), "aaaa...");
        assert_eq!(clip("aaaa, bbbbbbbb", 10), "aaaa...");
        assert_eq!(clip(" aaaaaaaaaaaa", 8), " aaaa...");
        assert_eq!(clip("short", 10), "short");
    }

    #[test]
    fn an_unchanged_description_may_stay_longer_than_a_lowered_limit() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let store = Store::new(root);
        let skill_md = |description: &str| FileEdit::Put {
            path: "SKILL.md".into(),
            content: format!("---\nname: example\ndescription: {description}\n---\nRead the notes."),
        };
        let long = "a".repeat(70);
        std::fs::write(root.join("config.yaml"), "skills:\n  index_desc_limit: 80").unwrap();
        let created = store
            .propose(vec![Operation {
                name: "example".into(),
                action: SkillAction::Create,
                expected_revision: None,
                files: vec![skill_md(&long)],
            }])
            .unwrap();
        store.resolve(&created.id, &created.revision, true).unwrap();
        std::fs::remove_file(root.join("config.yaml")).unwrap();
        let revision = store.read_snapshot("example").unwrap().skill.revision;
        let edit = |files| {
            store.propose(vec![Operation {
                name: "example".into(),
                action: SkillAction::Edit,
                expected_revision: Some(revision),
                files,
            }])
        };
        let notes = FileEdit::Put {
            path: "references/notes.md".into(),
            content: "More notes.".into(),
        };
        assert!(edit(vec![notes]).is_ok(), "an untouched description is grandfathered");
        assert!(edit(vec![skill_md(&"b".repeat(70))]).is_err(), "a new description meets the limit");
    }
}
