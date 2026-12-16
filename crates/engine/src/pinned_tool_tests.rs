use super::*;

#[test]
fn refresh_pinned_terminal_migrates_only_recognized_processes_definitions() {
    let [disabled, _] = processes::specs(false);
    let [enabled, _] = processes::specs(true);
    let mut legacy = enabled.clone();
    let paths = &mut legacy["function"]["parameters"]["properties"]["checkpoint_paths"];
    paths["minItems"] = json!(1);
    paths["description"] =
        json!("With workspace checkpoints enabled, select workspace-relative UTF-8 files for a foreground command's rollback.");

    let make = |owner: Option<&str>, spec: Value| {
        let mut owners = std::collections::BTreeMap::new();
        if let Some(owner) = owner {
            owners.insert("terminal".into(), owner.into());
        }
        history::PromptSnapshot {
            system: String::new(),
            host_system: None,
            plugin_prompt: String::new(),
            plugin_references: Vec::new(),
            tools: vec![spec],
            owners,
        }
    };

    // Legacy -> disabled refreshes cleanly.
    let refreshed = refresh_pinned_terminal(make(Some("processes"), legacy.clone()), &make(Some("processes"), disabled.clone()));
    assert_eq!(refreshed.tools[0], disabled);

    // Different owner in snapshot or live is left untouched.
    let foreign_pinned = refresh_pinned_terminal(make(Some("plugin"), legacy.clone()), &make(Some("processes"), disabled.clone()));
    assert_eq!(foreign_pinned.tools[0], legacy);
    let foreign_live = refresh_pinned_terminal(make(Some("processes"), legacy.clone()), &make(Some("plugin"), disabled.clone()));
    assert_eq!(foreign_live.tools[0], legacy);

    // Unrecognized schema is left untouched.
    let mut tampered = enabled.clone();
    tampered["function"]["description"] = json!("tampered");
    let kept = refresh_pinned_terminal(make(Some("processes"), tampered.clone()), &make(Some("processes"), disabled.clone()));
    assert_eq!(kept.tools[0], tampered);
}

#[test]
fn a_tool_with_a_pinned_schema_requires_its_live_owner_and_supported_definition() {
    let pinned = json!({"definition":"pinned"});
    let updated = json!({"definition":"refreshed"});
    assert!(pinned_tool_is_current(Some("stock"), Some(&pinned), Some("stock"), Some(&pinned)));
    assert!(!pinned_tool_is_current(Some("stock"), Some(&pinned), Some("stock"), Some(&updated)));
    assert!(!pinned_tool_is_current(Some("stock"), Some(&pinned), Some("other"), Some(&pinned)));
    assert!(!pinned_tool_is_current(Some("stock"), None, Some("stock"), Some(&pinned)));
    assert!(pinned_tool_is_current(Some("notes"), Some(&pinned), Some("notes"), Some(&updated)));
    assert!(pinned_tool_is_current(Some("delegate"), Some(&pinned), Some("delegate"), Some(&updated)));
    assert!(!pinned_tool_is_current(Some("delegate"), Some(&pinned), Some("delegate"), None));
}
