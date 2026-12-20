use crate::history::PromptSnapshot;
use serde_json::Value;
use std::path::Path;

pub(crate) fn identity(parts: &[&str]) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        digest.update(&(part.len() as u64).to_le_bytes());
        digest.update(part.as_bytes());
    }
    digest.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn scope(directory: &Path, profile: &Path, surface: &str) -> String {
    let profile = profile.canonicalize().unwrap_or_else(|_| profile.to_owned());
    let (owner, _) = crate::db::place(directory);
    let owner = owner.canonicalize().unwrap_or(owner);
    if profile == owner {
        format!("owner/{surface}")
    } else if let Ok(relative) = profile.strip_prefix(&owner) {
        let relative = relative.iter().map(|component| component.to_string_lossy()).collect::<Vec<_>>().join("/");
        format!("{}/{surface}", identity(&[&relative]))
    } else {
        format!("{}/{surface}", identity(&[&profile.to_string_lossy()]))
    }
}

pub(crate) fn safe_tool_definition(spec: &Value, credentials: &[String]) -> bool {
    match spec {
        Value::String(text) => !crate::privacy::contains_secret(text)
            && !credentials.iter().any(|key| !key.is_empty() && text.contains(key)),
        Value::Object(fields) => fields.iter().all(|(key, value)| {
            !credentials.iter().any(|secret| !secret.is_empty() && key.contains(secret))
                && safe_tool_definition(value, credentials)
        }),
        Value::Array(items) => items.iter().all(|item| safe_tool_definition(item, credentials)),
        _ => true,
    }
}

pub(crate) fn add_tools(
    snapshot: &mut PromptSnapshot,
    owner: &str,
    tools: impl IntoIterator<Item = Value>,
) {
    for spec in tools {
        if let Some(name) = spec["function"]["name"].as_str()
            && !snapshot.owners.contains_key(name)
        {
            snapshot.owners.insert(name.to_owned(), owner.to_owned());
            snapshot.tools.push(spec);
        }
    }
}

// Apply profile changes to this turn's copy. Keep the saved prompt and
// unrelated tools pinned so re-enabling notes preserves the original schema.
pub(crate) fn refresh_profile_tools(
    mut snapshot: PromptSnapshot,
    live: &PromptSnapshot,
    memory: Option<&Value>,
    credentials: &[String],
) -> PromptSnapshot {
    if memory.is_none() && snapshot.owners.get("memory").is_some_and(|owner| owner == "notes") {
        snapshot.tools.retain(|spec| spec["function"]["name"] != "memory");
        snapshot.owners.remove("memory");
    }
    let mut changed = false;
    for name in ["skills_list", "skill_view", "skill_manage"] {
        let current = live.owners.get(name).map(String::as_str);
        let pinned = snapshot.owners.get(name).map(String::as_str);
        match (pinned, current) {
            (Some("stock"), Some("stock")) => {}
            (Some("stock"), _) => {
                snapshot.owners.remove(name);
                snapshot
                    .tools
                    .retain(|spec| spec["function"]["name"] != name);
                changed = true;
            }
            (None, Some("stock")) => {
                if let Some(spec) = live
                    .tools
                    .iter()
                    .find(|spec| spec["function"]["name"] == name)
                    && safe_tool_definition(spec, credentials)
                    && !snapshot
                        .tools
                        .iter()
                        .any(|tool| tool["function"]["name"] == name)
                {
                    add_tools(&mut snapshot, "stock", [spec.clone()]);
                    changed = true;
                }
            }
            _ => {}
        }
    }
    if changed
        && let Some(builtin) = memory
        && snapshot
            .owners
            .get("memory")
            .is_some_and(|owner| owner == "notes")
    {
        refresh_memory_guidance(&mut snapshot.tools, builtin, credentials);
    }
    snapshot
}

fn refresh_memory_guidance(tools: &mut [Value], builtin: &Value, credentials: &[String]) {
    let Some(index) = tools
        .iter()
        .position(|spec| spec["function"]["name"] == "memory")
    else {
        return;
    };
    // Reproduce the stock hints without changing the saved memory schema.
    let original = tools[index].clone();
    let mut candidate = original.clone();
    candidate["function"]["description"] = builtin["function"]["description"].clone();
    if candidate != *builtin {
        return;
    }
    tools[index] = candidate;
    crate::memory::add_tool_guidance(tools, Some(builtin));
    if !safe_tool_definition(&tools[index], credentials) {
        tools[index] = original;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot() -> PromptSnapshot {
        PromptSnapshot {
            system: "pinned".into(),
            host_system: None,
            plugin_prompt: "current extension".into(),
            plugin_references: Vec::new(),
            tools: Vec::new(),
            owners: Default::default(),
        }
    }

    fn spec(name: &str, description: &str) -> Value {
        json!({"function":{"name":name,"description":description}})
    }

    #[test]
    fn opting_out_hides_only_the_pinned_notes_definition_for_this_turn() {
        let mut saved = snapshot();
        let memory = spec("memory", "Save notes");
        let read = spec("read_file", "read");
        add_tools(&mut saved, "notes", [memory.clone()]);
        add_tools(&mut saved, "stock", [read.clone()]);
        let mut live = snapshot();
        add_tools(&mut live, "plugin", [spec("memory", "Other store")]);
        let off = refresh_profile_tools(saved.clone(), &live, None, &[]);
        assert_eq!(off.tools, [read.clone()]);
        assert!(!off.owners.contains_key("memory"));
        assert_eq!(off.owners["read_file"], "stock");
        let on = refresh_profile_tools(saved.clone(), &saved, Some(&memory), &[]);
        assert_eq!(on.tools, [memory, read]);
        let plugin = refresh_profile_tools(live.clone(), &live, None, &[]);
        assert_eq!(plugin.tools, live.tools);
        assert_eq!(plugin.owners["memory"], "plugin");
    }

    #[test]
    fn a_revocation_removes_only_stock_skills_and_their_memory_hints() {
        let mut saved = snapshot();
        let memory = spec("memory", "Save notes");
        add_tools(&mut saved, "notes", [memory.clone()]);
        add_tools(
            &mut saved,
            "stock",
            [
                spec("skill_view", "view"),
                spec("skill_manage", "manage"),
                spec("read_file", "read"),
            ],
        );
        crate::memory::add_tool_guidance(&mut saved.tools, Some(&memory));
        assert!(saved.tools[0].to_string().contains("skill_manage"));
        let mut live = snapshot();
        add_tools(&mut live, "other", [spec("skill_view", "plugin")]);
        let next = refresh_profile_tools(saved, &live, Some(&memory), &[]);
        assert_eq!(next.system, "pinned");
        assert_eq!(next.plugin_prompt, "current extension");
        assert_eq!(next.tools, vec![memory, spec("read_file", "read")]);
        assert_eq!(next.owners.len(), 2);
        assert_eq!(next.owners["memory"], "notes");
        assert_eq!(next.owners["read_file"], "stock");
    }

    #[test]
    fn never_rebind_an_existing_owner_or_publish_a_definition_containing_credentials() {
        let mut saved = snapshot();
        let foreign = spec("skill_view", "plugin");
        let existing = spec("skills_list", "saved version");
        add_tools(&mut saved, "extension", [foreign.clone()]);
        add_tools(&mut saved, "stock", [existing.clone()]);
        let mut live = snapshot();
        add_tools(
            &mut live,
            "stock",
            [
                spec("skills_list", "new"),
                spec("skill_view", "new"),
                spec("skill_manage", "private-marker"),
            ],
        );
        let next = refresh_profile_tools(saved, &live, None, &["private-marker".into()]);
        assert_eq!(next.tools, vec![foreign, existing]);
        assert_eq!(next.owners["skill_view"], "extension");
        assert!(!next.owners.contains_key("skill_manage"));
    }

    #[test]
    fn preserve_unowned_entries_and_independent_memory_schemas() {
        let mut live = snapshot();
        add_tools(
            &mut live,
            "stock",
            [spec("skill_view", "new"), spec("skills_list", "list")],
        );
        let mut saved = snapshot();
        saved.tools.push(spec("skill_view", "legacy"));
        let memory = spec("memory", "base");
        let mut custom = memory.clone();
        custom["function"]["parameters"] = json!({"narrow":true});
        add_tools(&mut saved, "notes", [custom.clone()]);
        let next = refresh_profile_tools(saved, &live, Some(&memory), &[]);
        assert_eq!(
            next.tools,
            vec![
                spec("skill_view", "legacy"),
                custom,
                spec("skills_list", "list")
            ]
        );
        assert!(!next.owners.contains_key("skill_view"));
        assert_eq!(next.owners["skills_list"], "stock");
    }

    #[test]
    fn never_add_hints_to_plugin_memory_or_reintroduce_a_blocked_phrase() {
        let mut live = snapshot();
        add_tools(&mut live, "stock", [spec("skills_list", "list")]);
        let memory = spec("memory", "base");
        for (owner, credentials) in [
            ("extension", vec![]),
            ("notes", vec!["discover available".to_string()]),
        ] {
            let mut saved = snapshot();
            add_tools(&mut saved, owner, [memory.clone()]);
            let next = refresh_profile_tools(saved, &live, Some(&memory), &credentials);
            assert_eq!(next.tools[0], memory);
            assert_eq!(next.tools[1], spec("skills_list", "list"));
        }
    }
}
