//! Carries the supported settings of a reviewed profile's `config.yaml` into the Mercury profile.
//! A setting Mercury already holds a choice of its own for keeps that choice; the model and
//! provider are named for the operator to choose again, since their sign-ins do not move.
use super::stage::Staged;
use super::*;
use mercury_engine::settings::ProfileSettings;

pub(super) const INVALID_CONFIG: &str = "config.yaml is not valid YAML. Fix it and import again.";

/// Where each supported setting lives in `config.yaml`, and its Mercury name. The first path
/// found wins, so `agent.max_turns` is read before the older top-level `max_turns`.
const SETTINGS: [(&[&str], &str); 18] = [
    (&["timezone"], "timezone"),
    (&["agent", "max_turns"], "max_turns"),
    (&["max_turns"], "max_turns"),
    (&["approvals", "mode"], "approval_mode"),
    (&["approvals", "timeout"], "approval_timeout"),
    (&["checkpoints", "enabled"], "checkpoints_enabled"),
    (
        &["checkpoints", "max_snapshots"],
        "checkpoint_max_snapshots",
    ),
    (&["security", "redact_secrets"], "redact_secrets"),
    (&["memory", "memory_enabled"], "memory_enabled"),
    (&["memory", "user_profile_enabled"], "user_profile_enabled"),
    (&["memory", "memory_char_limit"], "memory_char_limit"),
    (&["memory", "user_char_limit"], "user_char_limit"),
    (&["display", "personality"], "personality"),
    (&["file_read_max_chars"], "file_read_max_chars"),
    (&["tool_output", "max_bytes"], "tool_output_bytes"),
    (&["tool_output", "max_lines"], "tool_output_lines"),
    (
        &["tool_output", "max_line_length"],
        "tool_output_line_length",
    ),
    (&["prompt_caching", "cache_ttl"], "prompt_cache_ttl"),
];

impl Library {
    pub(super) fn stage_settings(
        &self,
        root: &Path,
        preview: &ImportPreview,
    ) -> Result<Vec<Staged>> {
        let Some(item) = preview
            .items
            .iter()
            .find(|item| item.origin == "upstream:file:config.yaml")
        else {
            return Ok(vec![]);
        };
        let pending = |reason: String| {
            Staged::Pending(PreviewItem {
                reason,
                ..item.clone()
            })
        };
        let bytes = memory::reviewed_bytes(root, "config.yaml", preview)?;
        let config: Value = match serde_yaml::from_slice(&bytes) {
            Ok(config) => config,
            Err(_) => return Ok(vec![pending(INVALID_CONFIG.into())]),
        };
        let defaults = serde_json::to_value(ProfileSettings::default())?;
        let (mut applied, mut kept, mut refused) = (vec![], vec![], vec![]);
        let mut seen = HashSet::new();
        // An upstream memory toolset opt-out also covers external routes.
        // Never select a remote connector or start a managed store on import.
        let off = json!("off");
        let opt_out = memory::opted_out(&config).then_some(("memory_provider", &off));
        let settings = SETTINGS.into_iter().filter_map(|(path, key)| {
            let value = path.iter().try_fold(&config, |value, part| value.get(part))?;
            Some((key, value))
        });
        for (key, value) in settings.chain(opt_out) {
            if value.is_null()
                || value.as_str().is_some_and(|text| text.trim().is_empty())
                || !seen.insert(key)
            {
                continue;
            }
            let current = serde_json::to_value(ProfileSettings::load(self.root())?)?;
            if current[key] == *value {
                continue;
            }
            if current[key] != defaults[key] {
                kept.push(key.to_owned());
                continue;
            }
            let change = serde_json::Map::from_iter([(key.to_owned(), value.clone())]);
            match ProfileSettings::update(self.root(), &change) {
                Ok(_) => applied.push(key.to_owned()),
                Err(_) => refused.push(format!("{key} (invalid or unavailable setting)")),
            }
        }
        let mut parts = vec![];
        if !applied.is_empty() {
            parts.push(format!("Applied {}", applied.join(", ")));
        }
        if !kept.is_empty() {
            parts.push(format!(
                "Kept the Mercury profile's own {}",
                kept.join(", ")
            ));
        }
        if !refused.is_empty() {
            parts.push(format!("Not applied: {}", refused.join("; ")));
        }
        if parts.is_empty() {
            parts.push("Every supported setting already matches".into());
        }
        let reason = parts.join(". ");
        let mut staged = vec![if kept.is_empty() && refused.is_empty() {
            Staged::Copied(PreviewItem {
                reason,
                ..item.clone()
            })
        } else {
            pending(reason)
        }];
        if let Some(model) = model_note(&config) {
            staged.push(Staged::Pending(PreviewItem {
                kind: PreviewKind::Settings,
                origin: "upstream:setting:model".into(),
                label: "model".into(),
                disposition: Disposition::Transform,
                destination: None,
                folders: vec![],
                workspace: None,
                reason: model,
            }));
        }
        Ok(staged)
    }
}

fn text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// A display identifier is never a URL, command, credential or request header.
pub(super) fn route_label(value: &str) -> Option<&str> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    (!value.is_empty()
        && value.len() <= 128
        && !value.contains("//")
        && ![
            "sk-",
            "ghp_",
            "github_pat_",
            "xox",
            "bearer",
            "api_key",
            "token=",
            "secret=",
        ]
        .iter()
        .any(|prefix| lower.contains(prefix))
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/:".contains(&b)))
    .then_some(value)
}

fn display_model(model: &Value) -> Option<String> {
    let id = text(Some(model))
        .or_else(|| text(model.get("default")).or_else(|| text(model.get("model"))))?;
    let name = route_label(id).unwrap_or("a custom model");
    let provider = text(model.get("provider"))
        .and_then(route_label)
        .map(|provider| format!(" through {provider}"))
        .unwrap_or_default();
    Some(format!("{name}{provider}"))
}

/// Use only allowlisted route fields. Provider objects can also contain keys,
/// headers and authenticated URLs, none of which belong in a review.
pub(super) fn model_note(config: &Value) -> Option<String> {
    let model = config.get("model").and_then(display_model);
    let alternatives = config.get("fallback_providers").and_then(Value::as_array);
    let count = alternatives.map_or(0, Vec::len);
    if model.is_none() && count == 0 {
        return None;
    }
    let name = model.as_deref().unwrap_or("the default model");
    let fallbacks = match count {
        0 => String::new(),
        1 => " and 1 fallback provider".into(),
        n => format!(" and {n} fallback providers"),
    };
    let mut note = format!(
        "upstream used {name}{fallbacks}. Sign-ins do not move, so choose the provider and model in Mercury and sign in there"
    );
    for (index, entry) in alternatives.into_iter().flatten().take(16).enumerate() {
        if entry.is_object()
            && let Some(label) = display_model(entry)
        {
            note.push_str(&format!(". Fallback {} uses {label}", index + 1));
        }
    }
    Some(note)
}

#[cfg(test)]
mod tests;
