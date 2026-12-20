use super::*;

#[test]
fn refresh_requires_a_valid_bot_name_and_its_idle_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.clone().unwrap();
        let bot = library
            .create_bot("Helper", "", "Instructions", "")
            .unwrap();
        let profile = library.bot_profile(&bot.name).unwrap();
        app.bots.refresh(Some(&library));
        app.open_chat(library.bot_chat(&bot.name).unwrap());
        app.chat.ready = true;
        let _ = update(&mut app, Action::Edit(bot.name));
        let eligible = |app: &Mercury| app.bots.form.as_ref().unwrap().refresh_profile(app);
        assert_eq!(eligible(&app), Some(profile));
        app.running = true;
        assert_eq!(eligible(&app), None);
        app.running = false;
        let _ = update(&mut app, Action::Name("  ".into()));
        assert_eq!(eligible(&app), None);
    });
}

#[test]
fn groups_remain_readable_and_deletable_after_the_last_bot_is_removed() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let library = app.library.as_ref().unwrap().clone();
        let bots: Vec<_> = ["First", "Second"]
            .into_iter()
            .map(|name| library.create_bot(name, "", "", "").unwrap())
            .collect();
        let group = library
            .create_group(
                "Retained conversation",
                &bots.iter().map(|bot| bot.name.clone()).collect::<Vec<_>>(),
            )
            .unwrap();
        let chat = library.group_chat(&group.id).unwrap();
        {
            let mut session = mercury_engine::Session::open(&chat.directory).unwrap();
            session
                .record_turn(mercury_engine::Turn {
                    context: String::new(),
                    attachments: vec![],
                    prompt: "Keep this discussion".into(),
                    model: "fixture".into(),
                    entries: vec![mercury_engine::Entry::Assistant {
                        continuation: None,
                        text: "Saved discussion".into(),
                        calls: vec![],
                    }],
                    status: mercury_engine::Status::Complete,
                    message_times: vec![],
                })
                .unwrap();
        }
        library.touch_session(&chat.id).unwrap();
        for bot in &bots {
            library.delete_bot(&bot.name).unwrap();
        }
        app.bots.refresh(Some(&library));
        assert!(app.bots.bots.is_empty());
        assert_eq!(app.bots.groups.len(), 1);
        let shown = crate::profiles::tests::text_labels(sidebar(&app));
        assert!(shown.iter().any(|label| label == &group.name), "{shown:?}");
        assert!(!shown.iter().any(|label| label == "No bots yet"));

        let _ = update(&mut app, Action::OpenGroup(group.id.clone(), None));
        assert_eq!(app.current.as_ref().unwrap().id, chat.id);
        assert_eq!(
            mercury_engine::read_history(&chat.directory).unwrap().turns[0].prompt,
            "Keep this discussion"
        );
        let _ = update(&mut app, Action::DeleteGroup(group.id, None));
        let _ = update(&mut app, Action::ConfirmDelete);
        let archived = library.session(&chat.id).unwrap();
        assert!(archived.archived && archived.bot.is_none());
        assert!(app.bots.groups.is_empty());
        let shown = crate::profiles::tests::text_labels(sidebar(&app));
        assert!(
            shown.iter().any(|label| label == "No bots yet"),
            "{shown:?}"
        );
    });
}
