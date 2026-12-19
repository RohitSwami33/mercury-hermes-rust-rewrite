use super::*;

#[test]
fn only_a_delivered_skill_page_is_recorded_as_a_read() {
    use managed_skills::{FileEdit, Operation, SkillAction, Store};
    let profile = tempfile::tempdir().unwrap();
    let store = Store::new(profile.path());
    let body = format!("---\nname: demo\ndescription: Example\n---\nShort line\n{}\n", "x".repeat(40));
    let proposal = store.propose(vec![Operation {
        name: "demo".into(), action: SkillAction::Create, expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(), content: body }],
    }]).unwrap();
    store.resolve(&proposal.id, &proposal.revision, true).unwrap();
    let settings = settings::ProfileSettings { tool_output_line_length: 32, ..Default::default() };
    let read = |offset: u64| {
        let args = json!({"name":"managed:demo","offset":offset,"limit":1});
        let mut value = merge_skills(profile.path(), "skill_view", &args, Err(anyhow::anyhow!("no local skill"))).unwrap();
        let read = skill_use(&mut value);
        let page = skill_page::bound_tool("skill_view", value.to_string(), &settings);
        let page = match read {
            Some(read) => record_delivered_skill_page(profile.path(), read, page).unwrap(),
            None => page,
        };
        serde_json::from_str::<Value>(&page).unwrap()
    };
    let reads = || store.learning_graph(&[], Some("demo"), 0, 100, 0, 8).unwrap()["skills"][0]["usage"]
        .as_array().map_or(0, |usage| usage.iter().filter_map(|row| row["read_count"].as_u64()).sum::<u64>());

    let refused = read(6);
    assert!(refused["error"].as_str().is_some_and(|error| error.contains("exceeds the configured output limit")), "{refused}");
    assert_eq!(reads(), 0, "a read that delivered no skill content is not a use");

    let accepted = read(5);
    assert_eq!(accepted["content"].as_str().map(str::trim_end), Some("5|Short line"), "{accepted}");
    assert!(accepted.get("_skill_revision").is_none() && accepted.get("_skill_id").is_none(), "metadata stays out of the page");
    assert_eq!(reads(), 1, "the delivered page is one read");

    let receipt = || {
        let mut page = merge_skills(profile.path(), "skill_view", &json!({"name":"managed:demo"}),
            Err(anyhow::anyhow!("no local skill"))).unwrap();
        skill_use(&mut page).unwrap()
    };
    for page in [
        json!({"lines_returned":0,"content":"No more lines"}),
        json!({"content":""}),
    ] {
        let page = page.to_string();
        assert_eq!(record_delivered_skill_page(profile.path(), receipt(), page.clone()).unwrap(), page);
    }
    assert_eq!(reads(), 1);

    let unavailable = profile.path().join("unavailable");
    std::fs::write(&unavailable, "not a directory").unwrap();
    let page = record_delivered_skill_page(&unavailable, receipt(), json!({"content":"Instructions"}).to_string()).unwrap();
    let failure: Value = serde_json::from_str(&page).unwrap();
    assert!(failure["error"].as_str().is_some_and(|error| !error.is_empty()));
    assert!(failure.get("content").is_none());
}

#[test]
fn an_approved_skill_is_read_by_its_plain_name() {
    use managed_skills::{FileEdit, Operation, SkillAction, Store};
    let profile = tempfile::tempdir().unwrap();
    let store = Store::new(profile.path());
    let propose = |name: &str| store.propose(vec![Operation {
        name: name.into(), action: SkillAction::Create, expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(), content: format!("---\nname: {name}\ndescription: Example\n---\nInstructions\n") }],
    }]).unwrap();
    let approved = propose("meeting-notes");
    store.resolve(&approved.id, &approved.revision, true).unwrap();
    propose("pending-notes");
    let workspace = tempfile::tempdir().unwrap();
    let context = tools::Context::new(workspace.path()).unwrap();
    let view = |args: Value| merge_skills(profile.path(), "skill_view", &args, tools::invoke("skill_view", &args, &context));
    let plain = || json!({"name":"meeting-notes"});

    let mut page = view(plain()).unwrap();
    assert_eq!(page["id"], "managed:meeting-notes", "{page}");
    assert!(page["content"].as_str().unwrap().contains("Instructions"), "{page}");
    let revision = page["revision"].as_u64().unwrap().to_string();
    record_skill_read(profile.path(), &mut page).unwrap();
    let graph = store.learning_graph(&[], Some("meeting-notes"), 0, 100, 0, 8).unwrap();
    assert_eq!(graph["skills"][0]["usage"][0]["revision"], revision);
    assert_eq!(graph["skills"][0]["usage"][0]["read_count"], 1);
    assert!(view(json!({"name":"pending-notes"})).unwrap_err().is::<tools::WorkspaceSkillNotFound>());
    assert!(view(json!({"name":"catalog:fixture/meeting-notes"})).is_err());

    let write_workspace = |folder: &str| {
        let path = workspace.path().join(folder);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("SKILL.md"), "---\nname: meeting-notes\n---\nworkspace copy\n").unwrap();
    };
    write_workspace("skills/first");
    assert!(view(plain()).unwrap()["content"].as_str().unwrap().contains("workspace copy"));
    assert_eq!(view(json!({"name":"managed:meeting-notes"})).unwrap()["id"], "managed:meeting-notes");
    write_workspace("skills/second");
    assert!(view(plain()).unwrap_err().to_string().contains("Several skills have this name"));
    std::fs::remove_dir_all(workspace.path().join("skills")).unwrap();

    skill_catalog::put_documents(profile.path(), "fixture/", vec![
        ("fixture/meeting-notes".into(), "installed copy".into()),
    ]).unwrap();
    assert_eq!(view(plain()).unwrap()["content"], "installed copy");
    assert_eq!(view(json!({"name":"catalog:fixture/meeting-notes"})).unwrap()["content"], "installed copy");
    let error = view(json!({"name":"meeting-notes","file_path":"notes.md"})).unwrap_err();
    assert!(error.to_string().contains("supporting file"));
    skill_catalog::enable(profile.path(), "fixture/meeting-notes", false).unwrap();
    assert!(view(plain()).unwrap_err().to_string().contains("disabled or missing"));
}

#[test]
fn managed_view_records_the_served_revision() {
    use managed_skills::{FileEdit, Operation, SkillAction, Store};
    let profile = tempfile::tempdir().unwrap();
    let store = Store::new(profile.path());
    let proposal = store.propose(vec![Operation {
        name: "demo".into(), action: SkillAction::Create, expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(), content: "---\nname: demo\ndescription: Example\n---\nInstructions\n".into() }],
    }]).unwrap();
    store.resolve(&proposal.id, &proposal.revision, true).unwrap();
    let args = json!({"name":"managed:demo"});
    let mut value = merge_skills(profile.path(), "skill_view", &args, Err(anyhow::anyhow!("no local skill"))).unwrap();
    let revision = value["revision"].as_u64().unwrap().to_string();
    let mut past_end = value.clone();
    past_end["lines_returned"] = json!(0);
    past_end["total_lines"] = json!(1);
    assert!(skill_use(&mut past_end).is_none());
    let mut empty = value.clone();
    empty["lines_returned"] = json!(0);
    empty["total_lines"] = json!(0);
    assert!(skill_use(&mut empty).is_some(), "an empty document still has a revision");
    record_skill_read(profile.path(), &mut value).unwrap();
    let graph = store.learning_graph(&[], Some("demo"), 0, 100, 0, 8).unwrap();
    let usage = graph["skills"][0]["usage"].as_array().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["revision"], revision);
    assert_eq!(usage[0]["read_count"], 1);
    let missing = json!({"name":"managed:missing"});
    assert!(merge_skills(profile.path(), "skill_view", &missing, Err(anyhow::anyhow!("no local skill"))).is_err());
}

#[test]
fn workspace_reads_are_fingerprinted_and_failed_reads_do_not_count() {
    let profile = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let skill_dir = workspace.path().join("skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let path = skill_dir.join("SKILL.md");
    std::fs::write(&path, "---\nname: demo\n---\nfirst\n").unwrap();
    let context = tools::Context::new(workspace.path()).unwrap();
    let args = json!({"name":"demo"});
    let read = || merge_skills(profile.path(), "skill_view", &args, tools::invoke("skill_view", &args, &context));
    let mut value = read().unwrap();
    record_skill_read(profile.path(), &mut value).unwrap();
    assert!(value.get("_skill_revision").is_none());
    std::fs::write(&path, "---\nname: demo\n---\nsecond\n").unwrap();
    let mut value = read().unwrap();
    record_skill_read(profile.path(), &mut value).unwrap();
    let missing = json!({"name":"missing"});
    let error = merge_skills(
        profile.path(), "skill_view", &missing, tools::invoke("skill_view", &missing, &context),
    ).unwrap_err();
    assert_eq!(error.to_string(), "Skill not found in the workspace. Use skills_list to discover available skill IDs");
    let graph = managed_skills::Store::new(profile.path()).learning_graph(&[], None, 0, 100, 0, 8).unwrap();
    let skills = graph["skills"].as_array().unwrap();
    let observed = skills.iter().find(|skill| skill["source"] == "external").unwrap();
    assert_eq!(observed["usage"].as_array().unwrap().len(), 2);
}
#[test]
fn messages_have_images_detects_prior_user_and_tool_images() {
    let text_only = vec![json!({"role":"user","content":"hello"})];
    assert!(!messages_have_images(&text_only));
    let user_img = vec![
        json!({"role":"user","content":[{"type":"text","text":"look"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]}),
        json!({"role":"user","content":"follow-up text"}),
    ];
    assert!(messages_have_images(&user_img));
    let tool_img = vec![
        json!({"role":"tool","tool_call_id":"c1","content":"see media","tool_media":{"parts":[{"type":"media","mime":"image/png","data":"AA=="}]}}),
    ];
    assert!(messages_have_images(&tool_img));
}

mod live {
    use crate::{
        CancellationToken, Config, Session, Status,
        managed_skills::{FileEdit, Operation, SkillAction, Store},
        settings::ProfileSettings,
    };
    use axum::{
        Json, Router,
        extract::State,
        response::{Sse, sse::Event},
        routing::post,
    };
    use futures_util::stream;
    use serde_json::{Value, json};
    use std::{
        convert::Infallible,
        path::Path,
        sync::{Arc, Mutex},
    };

    type Requests = Arc<Mutex<Vec<Value>>>;

    async fn model(
        State(seen): State<Requests>,
        Json(body): Json<Value>,
    ) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
        let mut calls = seen.lock().unwrap();
        let step = calls.len();
        calls.push(body);
        let list = matches!(step, 1 | 3 | 5);
        let delta = if list {
            json!({"tool_calls":[{"index":0,"id":format!("list-{step}"),"type":"function",
            "function":{"name":"skills_list","arguments":"{}"}}]})
        } else {
            json!({"content":"done"})
        };
        let parts = [
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}).to_string(),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":if list {"tool_calls"} else {"stop"}}]}).to_string(),
        "[DONE]".to_owned()
    ];
        Sse::new(stream::iter(
            parts
                .into_iter()
                .map(|part| Ok(Event::default().data(part))),
        ))
    }

    fn configure(root: &Path, enabled: bool) {
        let changes = json!({"skill_tools":enabled, "approval_mode":"off"});
        ProfileSettings::update(root, changes.as_object().unwrap()).unwrap();
    }

    fn review(root: &Path, action: SkillAction, description: Option<&str>) {
        let writer = Store::new(root);
        let revision = writer
            .list(true)
            .unwrap()
            .into_iter()
            .next()
            .map(|skill| skill.revision);
        let files = description
            .into_iter()
            .map(|value| FileEdit::Put {
                path: "SKILL.md".into(),
                content: format!(
                    "---\nname: release\ndescription: {value}\n---\nPublish release notes.\n"
                ),
            })
            .collect();
        let proposal = writer
            .propose(vec![Operation {
                name: "release".into(),
                action,
                expected_revision: revision,
                files,
            }])
            .unwrap();
        let approver = Store::new(root);
        let current = approver.review(&proposal.id).unwrap();
        assert_eq!(current.revision, proposal.revision);
        approver
            .resolve(&proposal.id, &proposal.revision, true)
            .unwrap();
    }

    fn list_reply(request: &Value) -> Value {
        let entry = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|entry| entry["role"] == "tool")
            .unwrap();
        serde_json::from_str(entry["content"].as_str().unwrap()).unwrap()
    }

    async fn turn(session: &mut Session, config: &Config, prompt: &str) {
        let (tx, _rx) = async_channel::unbounded();
        session
            .turn(config.clone(), prompt.into(), tx, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            session.history().turns.last().unwrap().status,
            Status::Complete
        );
    }

    #[tokio::test]
    async fn one_open_session_sees_gateway_review_and_revocation_between_turns() {
        let seen = Requests::default();
        let app = Router::new()
            .route("/v1/chat/completions", post(model))
            .with_state(seen.clone());
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config {
            base_url: format!("http://{}/v1", socket.local_addr().unwrap()),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let server = tokio::spawn(async move {
            axum::serve(socket, app).await.unwrap();
        });
        let profile = tempfile::tempdir().unwrap();
        let chat = tempfile::tempdir().unwrap();
        let root = profile.path();
        configure(root, false);
        let mut session = Session::open_for_profile(chat.path(), None, root).unwrap();
        turn(&mut session, &config, "first").await;
        review(root, SkillAction::Create, Some("New guide"));
        configure(root, true);
        turn(&mut session, &config, "list guides").await;
        review(root, SkillAction::Edit, Some("Updated guide"));
        turn(&mut session, &config, "list again").await;
        review(root, SkillAction::Archive, None);
        turn(&mut session, &config, "check access").await;
        configure(root, false);
        turn(&mut session, &config, "last").await;
        server.abort();
        let calls = seen.lock().unwrap();
        assert_eq!(calls.len(), 8);
        for (index, call) in calls.iter().enumerate() {
            let tools = call["tools"].as_array().unwrap();
            let enabled = (1..=6).contains(&index);
            for name in ["skills_list", "skill_view", "skill_manage"] {
                assert_eq!(
                    tools
                        .iter()
                        .filter(|tool| tool["function"]["name"] == name)
                        .count(),
                    usize::from(enabled),
                    "{index} {name}"
                );
                if let Some(memory) = tools
                    .iter()
                    .find(|tool| tool["function"]["name"] == "memory")
                {
                    let description = memory["function"]["description"].as_str().unwrap();
                    assert_eq!(description.matches(name).count(), usize::from(enabled));
                }
            }
        }
        for (i, description) in [(2, "New guide"), (4, "Updated guide")] {
            let reply = list_reply(&calls[i]);
            let rows = reply["skills"].as_array().unwrap();
            let guide = rows
                .iter()
                .find(|row| row["id"] == "managed:release")
                .unwrap();
            assert_eq!(guide["description"], description);
        }
        let reply = list_reply(&calls[6]);
        assert!(
            !reply["skills"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == "managed:release")
        );
    }

    fn skills(root: &Path, workspace: &crate::tools::Context) -> Vec<Value> {
        let args = json!({});
        let local = crate::tools::invoke("skills_list", &args, workspace);
        crate::merge_skills(root, "skills_list", &args, local).unwrap()["skills"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn a_plugin_guide_and_a_reviewed_profile_copy_keep_both_owners_across_curation() {
        use crate::managed_skills::{ProposalOrigin, ProposalSource};
        use std::fs;
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let workspace = tempfile::tempdir().unwrap();
        let context = crate::tools::Context::new(workspace.path()).unwrap();
        let checkout = root.join("plugins/kit");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("plugin.json"), r#"{"name":"kit"}"#).unwrap();
        let owner = crate::plugins::stamp_fixture(
            root,
            crate::plugins::Installed {
                name: "kit".into(),
                enabled: true,
                skills: vec!["release".into()],
                ..Default::default()
            },
        );
        let publish = |enabled| {
            let mut installed = owner.clone();
            installed.enabled = enabled;
            fs::write(
                root.join("plugins/installed.json"),
                serde_json::to_vec(&[installed]).unwrap(),
            )
            .unwrap();
        };
        let id = "plugin/kit/release";
        let plugin =
            "---\nname: release\ndescription: |-\n  Plugin notes\n\n  发布说明\n---\nPlugin guide";
        crate::skill_catalog::put_documents(root, "plugin/kit/", vec![(id.into(), plugin.into())])
            .unwrap();
        publish(true);
        let store = Store::new(root);
        let body =
            "---\nname: release\ndescription: |-\n  First line\n  Second line\n---\nLocal guide\n";
        let proposal = store
            .propose_from(
                vec![Operation {
                    name: "release".into(),
                    action: SkillAction::Create,
                    expected_revision: None,
                    files: vec![FileEdit::Put {
                        path: "SKILL.md".into(),
                        content: body.into(),
                    }],
                }],
                ProposalSource {
                    origin: ProposalOrigin::AgentAuthored,
                    session_id: Some("fixture".into()),
                },
            )
            .unwrap();
        let listed = || skills(root, &context);
        let has = |name: &str| listed().iter().any(|row| row["id"] == name);
        assert!(has("catalog:plugin/kit/release"));
        assert!(!has("managed:release"));
        store
            .resolve(&proposal.id, &proposal.revision, true)
            .unwrap();
        store.set_pinned("release", 1, true).unwrap();
        let rows = listed();
        let installed = rows
            .iter()
            .find(|row| row["id"] == "catalog:plugin/kit/release")
            .unwrap();
        assert_eq!(installed["source"], "plugin");
        assert_eq!(installed["owner"], "kit");
        assert_eq!(installed["description"], "Plugin notes 发布说明");
        assert_eq!(
            installed["revision"],
            crate::skill_catalog::fingerprint(plugin.as_bytes())
        );
        let managed = rows
            .iter()
            .find(|row| row["id"] == "managed:release")
            .unwrap();
        assert_eq!(managed["owner"], "profile");
        assert_eq!(managed["source"], "managed");
        assert_eq!(managed["description"], "First line Second line");
        assert_eq!(managed["pinned"], true);
        assert_eq!(managed["protected"], false);
        assert_eq!(store.read("release", None, false).unwrap().content, body);

        let now = chrono::Utc::now().timestamp_millis();
        store.curator_status(now).unwrap();
        for days in [60, 120] {
            let status = store.curate_due(now + days * 86_400_000_i64).unwrap();
            assert_eq!((status.last_marked_stale, status.last_archived), (0, 0));
        }
        review(root, SkillAction::Edit, Some("Reviewed change"));
        let revised = Store::new(root).read_snapshot("release").unwrap();
        assert_eq!(revised.skill.description, "Reviewed change");
        assert!(revised.skill.pinned);
        assert_eq!(
            crate::skill_catalog::document(root, id).unwrap().as_deref(),
            Some(plugin)
        );
        publish(false);
        assert!(!has("catalog:plugin/kit/release"));
        assert!(has("managed:release"));
        let args = json!({"name":"catalog:plugin/kit/release"});
        assert!(
            crate::merge_skills(
                root,
                "skill_view",
                &args,
                Err(anyhow::anyhow!("no local copy"))
            )
            .is_err()
        );
        publish(true);
        assert!(has("catalog:plugin/kit/release"));
        fs::write(checkout.join("plugin.json"), r#"{"name":"tampered"}"#).unwrap();
        assert!(!has("catalog:plugin/kit/release"));
        assert!(has("managed:release"));
    }

    #[test]
    fn installed_and_workspace_descriptions_keep_one_row_before_clipping() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let dir = work.path().join("skills/item");
        std::fs::create_dir_all(&dir).unwrap();
        let doc = "---\nname: item\ndescription: |-\n  First\n\n  Second\n---\nBody";
        std::fs::write(dir.join("SKILL.md"), doc).unwrap();
        let workspace = crate::tools::Context::new(work.path()).unwrap();
        crate::skill_catalog::put_documents(
            root.path(),
            "custom/",
            vec![
                (
                    "custom/old".into(),
                    "description: First\u{2028}Second\nBody".into(),
                ),
                ("custom/item".into(), doc.into()),
            ],
        )
        .unwrap();
        let rows = skills(root.path(), &workspace);
        for id in ["catalog:custom/item", "catalog:custom/old", "skills/item"] {
            let row = rows
                .iter()
                .find(|row| row["id"] == id)
                .unwrap_or_else(|| panic!("missing {id}"));
            assert_eq!(row["description"], "First Second");
        }
        assert_eq!(
            crate::managed_skills::clip_description("ab\n\ncd ef", 8),
            "ab cd ef"
        );
    }

    #[test]
    fn filtering_the_skill_list_and_finding_a_plain_text_summary_are_independent() {
        let profile = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let workspace = crate::tools::Context::new(work.path()).unwrap();
        let dir = work.path().join("skills/plain");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "# Heading\n\n---\n  Plain summary  \nBody\n",
        )
        .unwrap();
        let rows = skills(profile.path(), &workspace);
        let row = rows.iter().find(|row| row["id"] == "skills/plain").unwrap();
        assert_eq!(row["description"], "Plain summary");
        crate::skill_catalog::put_documents(
            profile.path(),
            "custom/",
            vec![("custom/visible".into(), "description: Visible".into())],
        )
        .unwrap();
        for (category, expected) in [("CUSTOM", true), ("other", false)] {
            let args = json!({"category":category});
            let local = crate::tools::invoke("skills_list", &args, &workspace);
            let listed = crate::merge_skills(profile.path(), "skills_list", &args, local).unwrap();
            let names = listed["skills"].as_array().unwrap();
            assert_eq!(
                names
                    .iter()
                    .any(|row| row["id"] == "catalog:custom/visible"),
                expected
            );
        }
    }
}
