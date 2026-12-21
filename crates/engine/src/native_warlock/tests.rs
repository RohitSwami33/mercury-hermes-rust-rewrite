use super::*;
use crate::{history::PromptSnapshot, prompt_snapshot, tools};
use std::path::PathBuf;

struct Fixture {
    _temp: tempfile::TempDir,
    profile: PathBuf,
    root: PathBuf,
    context: tools::Context,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let profile = temp.path().join("profile");
        let bundle = temp.path().join("bundle");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&profile).unwrap();
        std::fs::create_dir_all(bundle.join("adapters")).unwrap();
        std::fs::write(root.join("worker.py"), "def work(): return 1\n").unwrap();
        ProfileSettings::update(
            &profile,
            json!({
                "approval_mode":"off", "mcp_tools":false,
                "warlock":{"enabled":true,"bundle":bundle},
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
        let context = tools::Context::new(&root).unwrap();
        Self {
            _temp: temp,
            profile,
            root,
            context,
        }
    }

    fn settings(&self) -> ProfileSettings {
        ProfileSettings::load(&self.profile).unwrap()
    }

    async fn open(&self, cache: &mut Option<Arc<Binding>>) -> Turn {
        Turn::open(cache, &self.context, &self.profile, &self.settings(), true)
            .await
            .unwrap()
    }

    async fn call(&self, turn: &Turn, name: &str, args: &str) -> (bool, Value) {
        let (events, approvals) = async_channel::unbounded();
        let call = ToolCall {
            id: "test".into(),
            name: name.into(),
            arguments: args.into(),
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            turn.call(
                &call,
                &events,
                &self.context,
                &self.profile,
                &self.settings(),
                &CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            approvals.is_empty(),
            "{name} unexpectedly asked for approval"
        );
        result
    }
}

#[tokio::test]
async fn native_turn_reuses_only_the_current_interactive_checkout() {
    let fixture = Fixture::new();
    let mut cache = None;
    let turn = fixture.open(&mut cache).await;
    let bound = cache.as_ref().unwrap().clone();
    assert!(turn.allowed(&fixture.settings()));
    assert!(profile_grants(&fixture.profile, &turn.settings));
    assert_eq!(turn.tool_specs().count(), 67);
    assert!(Arc::ptr_eq(
        &bound,
        fixture.open(&mut cache).await.binding.as_ref().unwrap()
    ));

    let mut disabled = fixture.settings();
    disabled.file_tools = false;
    assert!(!turn.allowed(&disabled));
    assert!(
        Turn::open(
            &mut cache,
            &fixture.context,
            &fixture.profile,
            &disabled,
            true
        )
        .await
        .is_none()
    );
    assert!(cache.is_none());

    let turn = fixture.open(&mut cache).await;
    assert!(
        Turn::open(
            &mut cache,
            &fixture.context,
            &fixture.profile,
            &fixture.settings(),
            false
        )
        .await
        .is_none()
    );
    assert!(cache.is_none());

    let other = fixture.root.with_file_name("other");
    std::fs::create_dir(&other).unwrap();
    let other_context = tools::Context::new(&other).unwrap();
    let old_binding = fixture.open(&mut cache).await.binding.unwrap();
    let new_binding = Turn::open(
        &mut cache,
        &other_context,
        &fixture.profile,
        &fixture.settings(),
        true,
    )
    .await
    .unwrap()
    .binding
    .unwrap();
    assert!(!Arc::ptr_eq(&old_binding, &new_binding));

    let old = fixture.root.with_file_name("old");
    std::fs::rename(&fixture.root, old).unwrap();
    std::fs::create_dir(&fixture.root).unwrap();
    assert!(fixture.context.verify_workspace().is_err());
    let replaced = fixture.open(&mut cache).await;
    assert!(replaced.binding.is_none());
    assert!(replaced.setup_error.unwrap().contains("replaced"));
    assert!(cache.is_none());
    let result = fixture.call(&turn, "warlock_status", "{}").await;
    assert!(
        !result.0,
        "a replaced checkout cannot use the original binding: {result:?}"
    );
}

#[tokio::test]
async fn unavailable_stdio_keeps_only_setup_and_help() {
    let fixture = Fixture::new();
    let mut cache = None;
    let native = fixture.open(&mut cache).await;
    ProfileSettings::update_warlock(&fixture.profile, |settings| {
        settings.use_mcp = true;
        settings.mcp_executable = Some(fixture.root.join("missing-mcp"));
    })
    .unwrap();
    assert!(!native.allowed(&fixture.settings()));
    assert!(!profile_grants(&fixture.profile, &native.settings));
    let sidecar = fixture.open(&mut cache).await;
    assert!(sidecar.binding.is_none());
    let names: Vec<_> = sidecar
        .tool_specs()
        .map(|value| value["function"]["name"].clone())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&json!("warlock_help")) && names.contains(&json!("warlock_status")));
    let (ok, status) = fixture.call(&sidecar, "warlock_status", "{}").await;
    assert!(ok, "{status}");
    assert_eq!(status["configured"], false);
    assert!(status["setup"].as_str().unwrap().contains("warlock-mcp"));
    let (ok, help) = fixture
        .call(&sidecar, "warlock_help", r#"{"topic":"manual"}"#)
        .await;
    assert!(ok, "{help}");
    assert!(help["text"].as_str().unwrap().contains("## Setup"));
    let (ok, help) = fixture
        .call(&sidecar, "warlock_help", r#"{"topic":"missing"}"#)
        .await;
    assert!(!ok && help["error"].is_object());
    for (tool, input, code) in [
        ("warlock_status", r#"{"extra":true}"#, "setup_required"),
        ("warlock_arcana_stats", "{}", "setup_required"),
        ("warlock_help", "[]", "invalid_arguments"),
    ] {
        let (ok, result) = fixture.call(&sidecar, tool, input).await;
        assert!(!ok, "{result}");
        assert_eq!(result["error"]["code"], code);
    }
}

#[test]
fn refresh_replaces_live_warlock_and_keeps_unrelated_pins() {
    let spec =
        |name: &str, description: &str| json!({"function":{"name":name,"description":description}});
    let snapshot = |system: &str| PromptSnapshot {
        system: system.into(),
        host_system: None,
        plugin_prompt: String::new(),
        plugin_references: Vec::new(),
        tools: Vec::new(),
        owners: Default::default(),
    };
    let mut pinned = snapshot("pinned");
    let mut live = snapshot("live");
    prompt_snapshot::add_tools(&mut pinned, "stock", [spec("file_read", "pinned reader")]);
    prompt_snapshot::add_tools(
        &mut pinned,
        "external",
        [spec("warlock_status", "old owner")],
    );
    prompt_snapshot::add_tools(
        &mut pinned,
        "native-warlock",
        [spec("warlock_old", "retired")],
    );
    prompt_snapshot::add_tools(&mut live, "stock", [spec("clock", "live stock")]);
    prompt_snapshot::add_tools(
        &mut live,
        "native-warlock",
        [
            spec("warlock_status", "status"),
            spec("warlock_private", "probe-credential"),
        ],
    );
    let refreshed = refresh_catalog(pinned, &live, &["probe-credential".into()]);
    assert_eq!(refreshed.system, "pinned");
    assert_eq!(
        refreshed.tools,
        vec![
            spec("file_read", "pinned reader"),
            spec("warlock_status", "status")
        ]
    );
    assert_eq!(
        refreshed.owners,
        [
            ("file_read".into(), "stock".into()),
            ("warlock_status".into(), "native-warlock".into())
        ]
        .into()
    );
}

#[test]
fn skill_catalog_and_pages_are_bound_to_the_requested_skill() {
    let profile = tempfile::tempdir().unwrap();
    let mut result = json!({"skills":[{"name":"local"}]});
    add_skills(profile.path(), &json!({}), &mut result);
    assert_eq!(result["skills"].as_array().unwrap().len(), 7);
    assert_eq!(result["skills"][0]["name"], "local");
    let skill = plugin::skills()
        .iter()
        .find(|skill| skill.name == "arcana")
        .unwrap();
    let page = skill_view(&json!({"name":"warlock:arcana","offset":2,"limit":2}))
        .unwrap()
        .unwrap();
    let lines = skill
        .document
        .lines()
        .skip(1)
        .take(2)
        .enumerate()
        .map(|(index, line)| format!("{}|{line}\n", index + 2))
        .collect::<String>();
    assert_eq!(page["name"], "arcana");
    assert_eq!(page["content"], lines);
    assert_eq!(page["lines_returned"], 2);
    assert_eq!(page["next_offset"], 4);
    assert_eq!(page["truncated"], true);
    let explicit = skill_view(&json!({
        "name":"warlock:arcana", "file_path":"./SKILL.md", "offset":2, "limit":2
    }))
    .unwrap()
    .unwrap();
    assert_eq!(explicit, page);
    let end = skill_view(&json!({"name":"warlock:arcana","offset":page["total_lines"],"limit":2}))
        .unwrap()
        .unwrap();
    assert_eq!(end["lines_returned"], 1);
    assert!(end["next_offset"].is_null());
    assert_eq!(end["truncated"], false);
    assert!(skill_view(&json!({"name":"arcana"})).is_none());
    assert!(
        skill_view(&json!({"name":"warlock:missing"}))
            .unwrap()
            .is_err()
    );
    assert!(
        skill_view(&json!({"name":"warlock:arcana","offset":0}))
            .unwrap()
            .is_err()
    );
    assert!(
        skill_view(&json!({"name":"warlock:arcana","limit":0}))
            .unwrap()
            .is_err()
    );
    assert_eq!(
        skill_view(&json!({"name":"warlock:arcana","file_path":"references/missing.md"}))
            .unwrap()
            .unwrap_err()
            .to_string(),
        "A supporting file for this bundled skill is unavailable"
    );
}

#[test]
fn profile_tool_switch_is_independent_of_external_mcp() {
    let mut settings = ProfileSettings {
        mcp_tools: false,
        ..Default::default()
    };
    assert!(!settings.tool_enabled("warlock_status"));
    assert!(!settings.warlock_available());
    settings.warlock = Some(WarlockSettings {
        enabled: true,
        ..Default::default()
    });
    assert!(settings.warlock_available());
    assert!(settings.tool_enabled("warlock_status"));
    assert!(!settings.tool_enabled("mcp_other__probe"));
    settings.file_tools = false;
    assert!(!settings.warlock_available());
    assert!(!settings.tool_enabled("warlock_status"));
}

#[tokio::test]
async fn native_write_rechecks_profile_before_running() {
    let fixture = Fixture::new();
    let turn = fixture.open(&mut None).await;
    let call = ToolCall {
        id: "revocation".into(),
        name: "warlock_lexicon_init".into(),
        arguments: r#"{"languages":["python"]}"#.into(),
    };
    let (events, receiver) = async_channel::unbounded();
    let settings = fixture.settings();
    let cancel = CancellationToken::new();
    let task = turn.call(
        &call,
        &events,
        &fixture.context,
        &fixture.profile,
        &settings,
        &cancel,
    );
    let revoke = async {
        let Event::Approval { call, answer, .. } = receiver.recv().await.unwrap() else {
            panic!("expected a Warlock approval");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&call.arguments).unwrap()["arguments"]["languages"],
            json!(["python"])
        );
        ProfileSettings::update_warlock(&fixture.profile, |settings| settings.enabled = false)
            .unwrap();
        assert!(!checkout_granted(
            &fixture.profile,
            &turn.settings,
            &fixture.context
        ));
        answer.send(true).await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(task, revoke)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), (false, crate::unavailable_tool()));
    assert!(!fixture.root.join(".warlock/lexicon").exists());
}

#[tokio::test]
async fn stdio_review_refuses_revoked_or_cancelled_consent() {
    use std::cell::Cell;
    let review = ToolCall {
        id: "review".into(),
        name: "warlock_test".into(),
        arguments: "{}".into(),
    };

    let (events, receiver) = async_channel::unbounded();
    let cancel = CancellationToken::new();
    assert!(!confirm_mcp_review(review.clone(), &events, 1, &cancel, || false).await);
    assert!(receiver.is_empty());

    for (accepted, revoke, interrupt) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let cancel = CancellationToken::new();
        let granted = Cell::new(true);
        let ask = confirm_mcp_review(review.clone(), &events, 1, &cancel, || granted.get());
        let respond = async {
            let Event::Approval { answer, .. } = receiver.recv().await.unwrap() else {
                panic!("expected MCP form confirmation");
            };
            granted.set(!revoke);
            answer.send(accepted).await.unwrap();
            if interrupt {
                cancel.cancel();
            }
        };
        let (decision, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(ask, respond)
        })
        .await
        .expect("Warlock asked for and completed consent");
        assert_eq!(decision, accepted && !revoke && !interrupt);
    }
}

#[tokio::test]
async fn stdio_binding_exposes_full_catalog_and_uses_its_status() {
    let Some(binary) = std::env::var_os("WARLOCK_MCP_TEST_EXE") else {
        return;
    };
    let fixture = Fixture::new();
    ProfileSettings::update_warlock(&fixture.profile, |settings| {
        settings.use_mcp = true;
        settings.mcp_executable = Some(binary.into());
    })
    .unwrap();
    let mut cache = None;
    let sidecar = fixture.open(&mut cache).await;
    assert_eq!(sidecar.tool_specs().count(), 67);
    let (ok, status) = fixture.call(&sidecar, "warlock_status", "{}").await;
    assert!(ok, "{status}");
    assert_eq!(status["versions"]["lexicon"], "0.5.3");
    let (ok, help) = fixture
        .call(&sidecar, "warlock_help", r#"{"topic":"tools"}"#)
        .await;
    assert!(ok, "{help}");
    assert_eq!(help["tools"].as_array().unwrap().len(), 67);

    let original = cache.as_ref().unwrap().clone();
    let reused = fixture.open(&mut cache).await;
    assert!(Arc::ptr_eq(&original, reused.binding.as_ref().unwrap()));
    original.server.as_ref().unwrap().lock().await.take();
    assert!(!fixture.call(&sidecar, "warlock_status", "{}").await.0);
    let replaced = fixture.open(&mut cache).await;
    assert!(!Arc::ptr_eq(&original, replaced.binding.as_ref().unwrap()));
    assert!(fixture.call(&replaced, "warlock_status", "{}").await.0);
}
