    use super::*;

    #[tokio::test]
    async fn a_member_tree_and_discovery_never_leak_scoped_out_projects_or_sessions() {
        use reliquary_governance::{Assignment, MembershipSource};
        let home = tempfile::tempdir().unwrap();
        let visible_dir = home.path().join("Visible");
        let hidden_dir = home.path().join("Hidden");
        fs::create_dir(&visible_dir).unwrap();
        fs::create_dir(&hidden_dir).unwrap();
        let mut config = GatewayConfig::new(
            home.path().join("data"),
            Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "fixture".into(),
                api_key: String::new(),
                ..Default::default()
            },
        );
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let visible = shared
            .library
            .create_project(&visible_dir, Some("Visible"), false)
            .unwrap();
        let hidden = shared
            .library
            .create_project(&hidden_dir, Some("Hidden"), false)
            .unwrap();
        let visible_chat = shared
            .library
            .create_session(Some(&visible.id), Some("Visible chat"))
            .unwrap();
        shared.library.touch_session(&visible_chat.id).unwrap();
        let hidden_chat = shared
            .library
            .create_session(Some(&hidden.id), Some("Hidden chat"))
            .unwrap();
        shared.library.touch_session(&hidden_chat.id).unwrap();
        shared
            .library
            .record_discovered_repos(vec![mercury_library::DiscoveredRepo {
                root: fs::canonicalize(&hidden_dir).unwrap(),
                label: "Hidden".into(),
            }])
            .unwrap();
        let identity = auth::mercury::VerifiedIdentity {
            issuer: "https://accounts.google.com".into(),
            subject: "project-scoped-fixture".into(),
        };
        let catalog = shared
            .auth
            .teams
            .initialize(
                &identity.issuer,
                reliquary_governance::VerifiedIdentity::from_verified_claims(
                    &identity.issuer,
                    "owner-fixture",
                ),
            )
            .unwrap();
        let owner = catalog.trusted_recovery_actor().unwrap();
        let scope = resource_scope(catalog.profile(), ScopeKind::Project, &visible.id);
        let member = MemberId::new();
        let role = RoleId::new();
        catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::SetScope {
                            scope,
                            definition: ScopeDefinition {
                                name: "Visible".into(),
                                kind: ScopeKind::Project,
                                rels: Default::default(),
                            },
                        },
                        PolicyChange::AddMember {
                            member,
                            source: MembershipSource::Teams,
                            identity: identity.policy_binding(),
                        },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "Project viewer".into(),
                                tier: 0,
                                permissions: [
                                    Permission::Access,
                                    permission("view_project").unwrap(),
                                    permission("view_session").unwrap(),
                                ]
                                .into(),
                                scopes: [scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(Assignment {
                            member,
                            role,
                            scope,
                        }),
                        PolicyChange::SetTeamsEnabled(true),
                    ],
                },
            )
            .unwrap();
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        };
        let tree = shared
            .dispatch("projects.tree", &json!({}), &peer)
            .await
            .unwrap();
        let text = tree.to_string();
        assert!(text.contains(&visible.id), "tree mismatch");
        assert!(!text.contains(&hidden.id), "hidden project leaked");
        assert!(
            !text.contains(&hidden_chat.id),
            "hidden session leaked"
        );
        assert_eq!(tree["scoped_session_ids"], json!([visible_chat.id]));
        let discovered = shared
            .dispatch("projects.discover_repos", &json!({}), &peer)
            .await
            .unwrap();
        let text = discovered.to_string();
        assert!(text.contains("Visible"), "discovered mismatch");
        assert!(!text.contains("Hidden"), "hidden repo leaked");
        drop(shared);
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn all_advertised_rpc_methods_are_explicitly_classified() {
        let methods: std::collections::BTreeSet<_> = crate::METHODS
            .iter()
            .chain(crate::methods::METHODS)
            .copied()
            .collect();
        assert_eq!(methods.len(), 261);
        assert!(!member_profile_read("profiles.configure"));
        assert!(member_profile_read("spawn_tree.list"));
        assert!(member_profile_read("spawn_tree.load"));
        assert!(!member_profile_read("spawn_tree.save"));
        assert!(member_profile_read("profiles.get_asset"));
        assert!(!member_profile_read("profiles.set_asset"));
        assert!(!member_profile_read("profiles.create"));
        assert_eq!(
            actions::classify("reload.env", &json!({})).unwrap(),
            actions::Operation {
                target: Target::Profile,
                actions: &["reload_env"]
            }
        );
        assert_eq!(
            actions::classify("session.context.refresh", &json!({}))
                .unwrap()
                .target,
            Target::UnscopedProfile
        );
        // Portal account balance reads belong to the account owner, like the
        // free-tier doors: members get neither discovery nor access.
        assert_eq!(
            actions::classify("billing.state", &json!({}))
                .unwrap()
                .target,
            Target::UnscopedProfile
        );
        // `request.answer` settles prompts by bare id across sessions, so it
        // has no session scope to authorize: members stay refused.
        assert_eq!(
            actions::classify("request.answer", &json!({}))
                .unwrap()
                .target,
            Target::UnscopedProfile
        );
        for method in methods {
            let params = match method {
                "session.mutate" => json!({"operation":"rename"}),
                "catalog.session.set" => json!({"pinned":true}),
                _ => json!({}),
            };
            assert!(actions::classify(method, &params).is_ok(), "{method}");
        }
        for method in [
            "delegation.list", "delegation.cancel", "delegation.status", "delegation.pause",
            "onboarding.state", "inbox.list", "inbox.read",
            "skill.protect", "skill.rollback", "skill.review.approve", "skill.review.get", "skill.review.list",
            "skill.review.reject",
        ] {
            assert_eq!(
                actions::classify(method, &json!({})).map(|operation| operation.target),
                Ok(Target::UnscopedProfile),
            );
        }
        // Bot-relay doors stay native-only: no member profile read, so members
        // neither discover nor call them (bot_delivery.list opens other
        // profiles' stores).
        for method in [
            "bot_delivery.list",
            "bot_relay.cancel",
            "bot_relay.deliver",
            "bot_relay.outbox.drain",
            "bot_relay.reply",
            "bot_relay.roster.sync",
            "bot_relay.settle"] {
            assert_eq!(
                actions::classify(method, &json!({})).map(|operation| operation.target),
                Ok(Target::UnscopedProfile),
                "{method}"
            );
            assert!(!member_profile_read(method), "{method}");
            assert!(!member_session_effect(method, &json!({})), "{method}");
        }
        // image.attach names a host file: native-only like the worker verbs
        // (the handler refuses non-local-native peers again). The bytes and
        // detach variants stage through the session like file.attach.
        assert_eq!(
            actions::classify("image.attach", &json!({})).map(|operation| operation.target),
            Ok(Target::UnscopedProfile)
        );
        assert!(!member_session_effect("image.attach", &json!({})));
        assert!(crate::permissions::operation("image.attach").is_none());
        for method in ["image.attach_bytes", "image.detach"] {
            let classified = actions::classify(method, &json!({"session_id":"s"})).unwrap();
            assert_eq!(classified.target, Target::Session, "{method}");
            assert_eq!(classified.actions, &["attach_files"], "{method}");
            assert!(member_session_effect(method, &json!({})), "{method}");
            assert!(crate::permissions::operation(method).is_none(), "{method}");
        }
        // pdf.attach splits the same way, by trimmed payload presence:
        // bytes stage through the session; a host path (even padded,
        // with no payload) stays native-only like image.attach.
        for params in [
            json!({"session_id":"s","content_base64":"QUJD"}),
            json!({"session_id":"s","data":" QUJD "}),
            json!({"session_id":"s","path":"/tmp/x.pdf","content_base64":"QUJD"}),
        ] {
            let classified = actions::classify("pdf.attach", &params).unwrap();
            assert_eq!(classified.target, Target::Session, "{params}");
            assert_eq!(classified.actions, &["attach_files"], "{params}");
        }
        assert!(member_session_effect("pdf.attach", &json!({"content_base64":"QUJD"})));
        for params in [
            json!({}),
            json!({"session_id":"s","path":"/tmp/x.pdf"}),
            json!({"session_id":"s","path":"  /tmp/x.pdf  "}),
            json!({"session_id":"s","path":"/tmp/x.pdf","content_base64":"  "}),
        ] {
            assert_eq!(
                actions::classify("pdf.attach", &params).map(|operation| operation.target),
                Ok(Target::UnscopedProfile),
                "{params}"
            );
            assert!(!member_session_effect("pdf.attach", &params), "{params}");
        }
        assert!(crate::permissions::operation("pdf.attach").is_none());
        // Worker verbs likewise stay native-only (private local client):
        // members neither discover nor call them, and scoped session grants
        // carry no operation entry for them.
        for method in ["worker.adopt", "worker.persist", "worker.register"] {
            assert_eq!(
                actions::classify(method, &json!({})).map(|operation| operation.target),
                Ok(Target::UnscopedProfile),
                "{method}"
            );
            assert!(!member_profile_read(method), "{method}");
            assert!(!member_session_effect(method, &json!({})), "{method}");
            assert!(crate::permissions::operation(method).is_none(), "{method}");
        }
        // Handoff verbs route session context to an external platform home
        // destination, like `session.handoff`/`messaging.send`: owner-only,
        // with no member profile read or session effect.
        for method in ["handoff.request", "handoff.state", "handoff.fail"] {
            assert_eq!(
                actions::classify(method, &json!({})).map(|operation| operation.target),
                Ok(Target::UnscopedProfile),
                "{method}"
            );
            assert!(!member_profile_read(method), "{method}");
            assert!(!member_session_effect(method, &json!({})), "{method}");
            assert!(crate::permissions::operation(method).is_none(), "{method}");
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn teams_revocation_fences_a_stalled_result_before_transcript_publication() {
        use reliquary_governance::{Assignment, MembershipSource};

        #[derive(Default)]
        struct Model {
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }
        let model = Arc::new(Model::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let fixture = Router::new()
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"fixture"}]})) }))
            .route("/v1/chat/completions", post(
                |State(model): State<Arc<Model>>, Json(request): Json<Value>| async move {
                    assert!(request["tools"].as_array().is_none_or(Vec::is_empty), "{request}");
                    assert!(request["messages"].as_array().unwrap().iter().any(|message| {
                        message["content"].as_str().is_some_and(|text| text.contains("governed prompt"))
                    }));
                    model.started.notify_one();
                    model.release.notified().await;
                    let data = json!({"choices":[{"index":0,"delta":{"content":"late protected answer"},"finish_reason":"stop"}]});
                    ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {data}\n\ndata: [DONE]\n\n"))
                }
            ))
            .with_state(model.clone());
        let provider = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("agent-settings.json"),
            r#"{"memory_provider":"off"}"#,
        )
        .unwrap();
        let mut config = GatewayConfig::new(
            home.path(),
            Config {
                base_url: format!("http://{endpoint}/v1"),
                model: "fixture".into(),
                api_key: "local-fixture".into(),
                ..Default::default()
            },
        );
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let identity = auth::mercury::VerifiedIdentity {
            issuer: "https://accounts.google.com".into(),
            subject: "scoped-fixture".into(),
        };
        let catalog = shared
            .auth
            .teams
            .initialize(
                &identity.issuer,
                reliquary_governance::VerifiedIdentity::from_verified_claims(
                    &identity.issuer,
                    "owner-fixture",
                ),
            )
            .unwrap();
        let owner = catalog.trusted_recovery_actor().unwrap();
        let scope = general_scope(catalog.profile());
        let member = MemberId::new();
        let role = RoleId::new();
        let assignment = Assignment {
            member,
            role,
            scope,
        };
        let granted = catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::AddMember {
                            member,
                            source: MembershipSource::Teams,
                            identity: identity.policy_binding(),
                        },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "Participate".into(),
                                tier: 0,
                                permissions: [Permission::Access].into(),
                                scopes: [scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(assignment),
                        PolicyChange::SetTeamsEnabled(true),
                    ],
                },
            )
            .unwrap();
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        };
        let created = shared
            .dispatch("session.create", &json!({"title":"Governed chat"}), &peer)
            .await
            .unwrap();
        let id = created["session_id"].as_str().unwrap();
        let live = shared.session(id).await.unwrap();
        let submitted = shared
            .dispatch(
                "prompt.submit",
                &json!({"session_id":id,"text":"governed prompt"}),
                &peer,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), model.started.notified())
            .await
            .unwrap();

        {
            // Keep final publication from obtaining the outbox until withdrawal has committed.
            let _outbox = lock(&live.view);
            model.release.notify_one();
            catalog
                .apply(
                    &owner,
                    &PolicyMutation {
                        request_id: RequestId::new(),
                        expected_revision: granted.revision,
                        changes: vec![PolicyChange::RevokeAssignment(assignment)],
                    },
                )
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let frame: Value = serde_json::from_str(&peer.events.next().await).unwrap();
                let event = frame["params"]["type"].as_str().unwrap_or("").to_owned();
                assert_ne!(
                    event, "message.delta",
                    "Restricted output is disclosed after the terminal fence"
                );
                if event == "message.complete" {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            shared
                .dispatch("session.history", &json!({"session_id":id}), &peer)
                .await
                .is_err()
        );
        let saved = read_record(&live.dir).unwrap();
        assert!(saved.history.turns.is_empty());
        let receipt = saved
            .authority
            .unwrap()
            .receipts
            .into_iter()
            .find(|receipt| submitted["admission_id"] == receipt.id)
            .unwrap();
        assert_eq!(receipt.outcome.as_deref(), Some("interrupted"));
        assert!(
            !receipt
                .result
                .unwrap()
                .to_string()
                .contains("late protected answer")
        );
        drop(live);
        drop(shared);
        gateway.shutdown().await.unwrap();
        provider.abort();
    }

    #[tokio::test]
    async fn a_member_moves_a_chat_only_into_a_project_scope_they_may_publish_to() {
        use reliquary_governance::MembershipSource;

        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("agent-settings.json"),
            r#"{"memory_provider":"off"}"#)
        .unwrap();
        let (site, docs) = (home.path().join("site"), home.path().join("docs"));
        fs::create_dir(&site).unwrap();
        fs::create_dir(&docs).unwrap();
        let mut config = GatewayConfig::new(
            home.path(),
            Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "fixture".into(),
                api_key: "fixture".into(),
                ..Default::default()
            });
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let library = shared.library.clone();
        let site_project = library.create_project(&site, Some("Site"), false).unwrap();
        let docs_project = library.create_project(&docs, Some("Docs"), false).unwrap();
        let identity = auth::mercury::VerifiedIdentity {
            issuer: "https://accounts.google.com".into(),
            subject: "move-fixture".into() };
        let catalog = shared
            .auth
            .teams
            .initialize(
                &identity.issuer,
                reliquary_governance::VerifiedIdentity::from_verified_claims(
                    &identity.issuer,
                    "owner-fixture"))
            .unwrap();
        let owner = catalog.trusted_recovery_actor().unwrap();
        let profile = catalog.profile();
        let site_scope = resource_scope(profile, ScopeKind::Project, &site_project.id);
        let docs_scope = resource_scope(profile, ScopeKind::Project, &docs_project.id);
        let member = MemberId::new();
        let role = RoleId::new();
        let granted = catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::SetScope {
                            scope: site_scope,
                            definition: ScopeDefinition {
                                name: "Site".into(),
                                kind: ScopeKind::Project,
                                rels: Default::default() } },
                        PolicyChange::SetScope {
                            scope: docs_scope,
                            definition: ScopeDefinition {
                                name: "Docs".into(),
                                kind: ScopeKind::Project,
                                rels: Default::default() } },
                        PolicyChange::AddMember {
                            member,
                            source: MembershipSource::Teams,
                            identity: identity.policy_binding() },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "Participate".into(),
                                tier: 0,
                                permissions: [
                                    Permission::Access,
                                    Permission::Host(
                                        HostAction::new("mercury.rename_session").unwrap())]
                                .into(),
                                scopes: [site_scope, docs_scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(Assignment {
                            member,
                            role,
                            scope: site_scope }),
                        PolicyChange::SetTeamsEnabled(true),
                    ],
                },
            )
            .unwrap();
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity.clone())),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        };
        let created = shared
            .dispatch(
                "session.create",
                &json!({"title":"Site chat","project_id":site_project.id}),
                &peer)
            .await
            .unwrap();
        let id = created["session_id"].as_str().unwrap().to_owned();
        shared
            .dispatch("session.close", &json!({"session_id":id}), &peer)
            .await
            .unwrap();
        let saved = fs::read(library.session_dir(&id).unwrap().join("gateway.json")).unwrap();

        // The member works in Site; the destination scope is Docs, which they hold nothing in.
        let denied = shared
            .dispatch(
                "catalog.session.move",
                &json!({"session_id":id,"project_id":docs_project.id}),
                &peer)
            .await
            .unwrap_err();
        assert_eq!(denied.code, 4403);
        assert_eq!(
            library.session(&id).unwrap().project_id.as_deref(),
            Some(site_project.id.as_str()),
            "a refused move changes nothing"
        );
        assert_eq!(
            library.workspace_for_session(&id).unwrap(),
            Some(fs::canonicalize(&site).unwrap()),
            "the refused move leaves the workspace where it was"
        );
        assert_eq!(
            fs::read(library.session_dir(&id).unwrap().join("gateway.json")).unwrap(),
            saved,
            "the refused move leaves the chat's own settings untouched"
        );

        // Granting the destination scope allows the move, and the workspace follows it.
        catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: granted.revision,
                    changes: vec![PolicyChange::AssignRole(Assignment {
                        member,
                        role,
                        scope: docs_scope })],
                },
            )
            .unwrap();
        let moved = shared
            .dispatch(
                "catalog.session.move",
                &json!({"session_id":id,"project_id":docs_project.id}),
                &peer)
            .await
            .unwrap();
        assert_eq!(moved["session"]["project_id"], json!(docs_project.id));
        assert_eq!(
            Settings::read(&library.session_dir(&id).unwrap())
                .unwrap()
                .cwd
                .as_deref(),
            Some(fs::canonicalize(&docs).unwrap().as_path())
        );
        drop(shared);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_member_cannot_smuggle_move_hide_or_branch_across_scopes() {
        use reliquary_governance::MembershipSource;

        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
        let (site, docs) = (home.path().join("site"), home.path().join("docs"));
        fs::create_dir(&site).unwrap();
        fs::create_dir(&docs).unwrap();
        let mut config = GatewayConfig::new(home.path(), Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() });
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let library = shared.library.clone();
        let site_project = library.create_project(&site, Some("Site"), false).unwrap();
        let docs_project = library.create_project(&docs, Some("Docs"), false).unwrap();
        // Stored chats with one turn each: a Site parent whose branch child
        // lives in Docs, a Docs chat, and a stored-only Docs parent.
        let with_turn = |summary: &mercury_library::SessionSummary| {
            let mut history = mercury_engine::History::default();
            history.turns.push(mercury_engine::Turn {
                message_times: vec![],
                context: String::new(),
                attachments: vec![],
                prompt: "a question".to_owned(),
                model: "fixture".to_owned(),
                entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
                status: mercury_engine::Status::Complete,
            });
            mercury_engine::restore_conversation(&summary.directory, serde_json::to_value(&history).unwrap()).unwrap();
        };
        let site_parent = library.create_session(Some(&site_project.id), Some("Site parent")).unwrap();
        with_turn(&site_parent);
        let docs_child = library.branch_session_keyed(&site_parent.id, None, None, None).unwrap();
        library.move_session_workspace(&docs_child.id, &docs).unwrap();
        let docs_chat = library.create_session(Some(&docs_project.id), Some("Docs chat")).unwrap();
        let docs_parent = library.create_session(Some(&docs_project.id), Some("Docs parent")).unwrap();
        with_turn(&docs_parent);

        let identity = auth::mercury::VerifiedIdentity { issuer: "https://accounts.google.com".into(), subject: "stored-move-fixture".into() };
        let catalog = shared.auth.teams.initialize(&identity.issuer, reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture")).unwrap();
        let owner = catalog.trusted_recovery_actor().unwrap();
        let profile = catalog.profile();
        let site_scope = resource_scope(profile, ScopeKind::Project, &site_project.id);
        let docs_scope = resource_scope(profile, ScopeKind::Project, &docs_project.id);
        let member = MemberId::new();
        let role = RoleId::new();
        let granted = catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::SetScope { scope: site_scope, definition: ScopeDefinition { name: "Site".into(), kind: ScopeKind::Project, rels: Default::default() } },
                        PolicyChange::SetScope { scope: docs_scope, definition: ScopeDefinition { name: "Docs".into(), kind: ScopeKind::Project, rels: Default::default() } },
                        PolicyChange::AddMember { member, source: MembershipSource::Teams, identity: identity.policy_binding() },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "Participate".into(),
                                tier: 0,
                                permissions: [
                                    Permission::Access,
                                    Permission::CreateSession,
                                    Permission::ViewSession,
                                    Permission::Host(HostAction::new("mercury.set_session_cwd").unwrap()),
                                    Permission::Host(HostAction::new("mercury.archive_session").unwrap()),
                                ].into(),
                                scopes: [site_scope, docs_scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(Assignment { member, role, scope: site_scope }),
                        PolicyChange::SetTeamsEnabled(true),
                    ],
                },
            )
            .unwrap();
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity.clone())),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        };
        let call = |method: &str, params: Value| {
            let shared = shared.clone();
            let peer = peer.clone();
            let method = method.to_owned();
            async move { shared.dispatch(&method, &params, &peer).await }
        };

        // IDOR: authorized on the Site chat, smuggling the Docs chat as
        // session_key must not move it.
        let smuggled = call("session.workspace.move", json!({"session_id":site_parent.id,"session_key":docs_chat.id,"cwd":site})).await.unwrap_err();
        assert_eq!(smuggled.code, 4403, "{smuggled:?}");
        assert_eq!(library.session(&docs_chat.id).unwrap().project_id.as_deref(), Some(docs_project.id.as_str()));
        assert_eq!(library.workspace_for_session(&docs_chat.id).unwrap(), Some(fs::canonicalize(&docs).unwrap()));

        // Destination scope: moving the Site chat into Docs needs Docs too.
        let dest = call("session.workspace.move", json!({"session_id":site_parent.id,"cwd":docs})).await.unwrap_err();
        assert_eq!(dest.code, 4403, "{dest:?}");
        assert_eq!(library.session(&site_parent.id).unwrap().project_id.as_deref(), Some(site_project.id.as_str()));
        // Moving within Site (source and destination scope agree) works.
        call("session.workspace.move", json!({"session_id":site_parent.id,"cwd":site})).await.unwrap();

        // Hiding flips the lineage, whose Docs child the member cannot see.
        let hide = call("session.set_hidden", json!({"session_id":site_parent.id,"hidden":true})).await.unwrap_err();
        assert_eq!(hide.code, 4403, "{hide:?}");
        assert!(!library.session(&site_parent.id).unwrap().hidden);
        assert!(!library.session(&docs_child.id).unwrap().hidden);

        // Branching a Docs parent is refused on the parent's scope before
        // any live session is opened for it.
        assert!(!shared.sessions.lock().await.contains_key(&docs_parent.id));
        let branch = call("session.branch_stored", json!({"parent_session_id":docs_parent.id})).await.unwrap_err();
        assert_eq!(branch.code, 4403, "{branch:?}");
        assert!(!shared.sessions.lock().await.contains_key(&docs_parent.id), "the refused branch opens no live slot");
        assert_eq!(library.branches(&docs_parent.id).unwrap().len(), 0);

        // Branching into a Docs cwd from a Site parent is refused too, and
        // copies nothing.
        let dest_branch = call("session.branch_stored", json!({"parent_session_id":site_parent.id,"cwd":docs})).await.unwrap_err();
        assert_eq!(dest_branch.code, 4403, "{dest_branch:?}");
        assert_eq!(library.branches(&site_parent.id).unwrap().len(), 1);

        // Granting Docs opens the same calls.
        catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: granted.revision,
                    changes: vec![PolicyChange::AssignRole(Assignment { member, role, scope: docs_scope })],
                },
            )
            .unwrap();
        let branched = call("session.branch_stored", json!({"parent_session_id":docs_parent.id})).await.unwrap();
        let child = branched["stored_session_id"].as_str().unwrap().to_owned();
        assert_eq!(library.session(&child).unwrap().project_id.as_deref(), Some(docs_project.id.as_str()));
        call("session.workspace.move", json!({"session_id":site_parent.id,"cwd":docs})).await.unwrap();
        assert_eq!(library.session(&site_parent.id).unwrap().project_id.as_deref(), Some(docs_project.id.as_str()));
        drop(shared);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_member_needs_cwd_and_create_permissions_on_the_scopes_branching_touches() {
        use reliquary_governance::MembershipSource;

        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
        let (site, docs) = (home.path().join("site"), home.path().join("docs"));
        fs::create_dir(&site).unwrap();
        fs::create_dir(&docs).unwrap();
        let mut config = GatewayConfig::new(home.path(), Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() });
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let library = shared.library.clone();
        let site_project = library.create_project(&site, Some("Site"), false).unwrap();
        let docs_project = library.create_project(&docs, Some("Docs"), false).unwrap();
        let with_turn = |summary: &mercury_library::SessionSummary| {
            let mut history = mercury_engine::History::default();
            history.turns.push(mercury_engine::Turn {
                message_times: vec![],
                context: String::new(),
                attachments: vec![],
                prompt: "a question".to_owned(),
                model: "fixture".to_owned(),
                entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
                status: mercury_engine::Status::Complete,
            });
            mercury_engine::restore_conversation(&summary.directory, serde_json::to_value(&history).unwrap()).unwrap();
        };
        let site_parent = library.create_session(Some(&site_project.id), Some("Site parent")).unwrap();
        with_turn(&site_parent);
        let docs_parent = library.create_session(Some(&docs_project.id), Some("Docs parent")).unwrap();
        with_turn(&docs_parent);

        let identity = auth::mercury::VerifiedIdentity { issuer: "https://accounts.google.com".into(), subject: "branch-cwd-fixture".into() };
        let catalog = shared.auth.teams.initialize(&identity.issuer, reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture")).unwrap();
        let owner = catalog.trusted_recovery_actor().unwrap();
        let profile = catalog.profile();
        let site_scope = resource_scope(profile, ScopeKind::Project, &site_project.id);
        let docs_scope = resource_scope(profile, ScopeKind::Project, &docs_project.id);
        let peer_for = |identity: &auth::mercury::VerifiedIdentity| {
            let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
            Peer {
                id: new_id(),
                events: Arc::default(),
                stop: CancellationToken::new(),
                canonical: true,
                local_native: false,
                provider_admin: false,
                verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity.clone())),
                member: Some(actor),
                principal: None,
                allow_unattached: false,
            }
        };

        // Phase 1: create+view on both scopes, but no `set_session_cwd`
        // anywhere. Branching with a cwd re-homes the child through an
        // internal move, so it needs that permission on the destination
        // and parent scopes too.
        let member = MemberId::new();
        let role = RoleId::new();
        let granted = catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::SetScope { scope: site_scope, definition: ScopeDefinition { name: "Site".into(), kind: ScopeKind::Project, rels: Default::default() } },
                        PolicyChange::SetScope { scope: docs_scope, definition: ScopeDefinition { name: "Docs".into(), kind: ScopeKind::Project, rels: Default::default() } },
                        PolicyChange::AddMember { member, source: MembershipSource::Teams, identity: identity.policy_binding() },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "BranchWithoutMove".into(),
                                tier: 0,
                                permissions: [Permission::Access, Permission::CreateSession, Permission::ViewSession].into(),
                                scopes: [site_scope, docs_scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(Assignment { member, role, scope: site_scope }),
                        PolicyChange::AssignRole(Assignment { member, role, scope: docs_scope }),
                        PolicyChange::SetTeamsEnabled(true),
                    ],
                },
            )
            .unwrap();
        let peer1 = peer_for(&identity);
        let call1 = |method: &str, params: Value| {
            let shared = shared.clone();
            let peer = peer1.clone();
            let method = method.to_owned();
            async move { shared.dispatch(&method, &params, &peer).await }
        };
        let refused = call1("session.branch_stored", json!({"parent_session_id":site_parent.id,"cwd":docs})).await.unwrap_err();
        assert_eq!(refused.code, 4403, "{refused:?}");
        assert_eq!(library.branches(&site_parent.id).unwrap().len(), 0, "the refused branch copies nothing");
        assert!(
            !library.sessions(Some(&docs_project.id)).unwrap().iter().any(|s| s.parent_id.as_deref() == Some(site_parent.id.as_str())),
            "no child is homed at the destination"
        );
        // Without a cwd the same member branches fine: create+view suffice.
        let branched = call1("session.branch_stored", json!({"parent_session_id":site_parent.id})).await.unwrap();
        let child = branched["stored_session_id"].as_str().unwrap().to_owned();
        assert_eq!(library.session(&child).unwrap().project_id.as_deref(), Some(site_project.id.as_str()));

        // Phase 2: a member who may create in Site and only view in Docs
        // must not branch a Docs parent by naming the Site project: the
        // child inherits the parent's project, so creation is authorized
        // on the parent's scope.
        let identity2 = auth::mercury::VerifiedIdentity { issuer: "https://accounts.google.com".into(), subject: "branch-create-fixture".into() };
        let member2 = MemberId::new();
        let (site_role, docs_role) = (RoleId::new(), RoleId::new());
        catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: granted.revision,
                    changes: vec![
                        PolicyChange::AddMember { member: member2, source: MembershipSource::Teams, identity: identity2.policy_binding() },
                        PolicyChange::CreateRole {
                            role: site_role,
                            definition: RoleDefinition {
                                name: "SiteCreator".into(),
                                tier: 0,
                                permissions: [Permission::Access, Permission::CreateSession, Permission::ViewSession].into(),
                                scopes: [site_scope].into(),
                            },
                        },
                        // No `Access` here: it implies create/view/use on
                        // the scope, which would hide the missing create.
                        PolicyChange::CreateRole {
                            role: docs_role,
                            definition: RoleDefinition {
                                name: "DocsViewer".into(),
                                tier: 0,
                                permissions: [Permission::ViewSession].into(),
                                scopes: [docs_scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(Assignment { member: member2, role: site_role, scope: site_scope }),
                        PolicyChange::AssignRole(Assignment { member: member2, role: docs_role, scope: docs_scope }),
                    ],
                },
            )
            .unwrap();
        let peer2 = peer_for(&identity2);
        let smuggled = shared
            .dispatch("session.branch", &json!({"session_id":docs_parent.id,"project_id":site_project.id}), &peer2)
            .await
            .unwrap_err();
        assert_eq!(smuggled.code, 4403, "{smuggled:?}");
        assert_eq!(library.branches(&docs_parent.id).unwrap().len(), 0, "the refused branch copies nothing");
        // Branching the Site parent works on the parent's own scope.
        let before = library.branches(&site_parent.id).unwrap().len();
        shared.dispatch("session.branch", &json!({"session_id":site_parent.id}), &peer2).await.unwrap();
        let branches = library.branches(&site_parent.id).unwrap();
        assert_eq!(branches.len(), before + 1);
        assert_eq!(branches.last().unwrap().project_id.as_deref(), Some(site_project.id.as_str()));
        drop(shared);
        gateway.shutdown().await.unwrap();
    }

#[tokio::test]
    async fn projects_member_tree_discovery_and_for_cwd_respect_each_scope() {
        use reliquary_governance::{Assignment, MembershipSource};
        let home = tempfile::tempdir().unwrap();
        let visible_dir = home.path().join("Visible");
        let visible_two_dir = home.path().join("VisibleTwo");
        let hidden_one_dir = home.path().join("HiddenOne");
        let hidden_two_dir = visible_dir.join("HiddenTwo");
        let cwd_rank = hidden_two_dir.join("sub");
        fs::create_dir_all(&cwd_rank).unwrap();
        for dir in [&visible_two_dir, &hidden_one_dir] {
            fs::create_dir(dir).unwrap();
        }
        let mut config = GatewayConfig::new(
            home.path().join("data"),
            Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "fixture".into(),
                api_key: String::new(),
                ..Default::default()
            },
        );
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let visible = shared
            .library
            .create_project(&visible_dir, Some("Visible"), false)
            .unwrap();
        let visible_two = shared
            .library
            .create_project(&visible_two_dir, Some("VisibleTwo"), false)
            .unwrap();
        let hidden_one = shared
            .library
            .create_project(&hidden_one_dir, Some("HiddenOne"), false)
            .unwrap();
        let hidden_two = shared
            .library
            .create_project(&hidden_two_dir, Some("HiddenTwo"), false)
            .unwrap();
        // A long folder that never matches the ranking cwd below: ranking by
        // longest folder overall would pick Visible for a cwd that is
        // actually deepest under HiddenTwo.
        shared
            .library
            .add_folder(
                &visible.id,
                &visible_dir.join("a-very-long-nonmatching-folder-for-ranking"),
                None,
                false,
            )
            .unwrap();
        let visible_chat = shared
            .library
            .create_session(Some(&visible.id), Some("Visible chat"))
            .unwrap();
        shared.library.touch_session(&visible_chat.id).unwrap();
        let visible_two_chat = shared
            .library
            .create_session(Some(&visible_two.id), Some("Session hidden chat"))
            .unwrap();
        shared.library.touch_session(&visible_two_chat.id).unwrap();
        let hidden_one_chat = shared
            .library
            .create_session(Some(&hidden_one.id), Some("Hidden one chat"))
            .unwrap();
        shared.library.touch_session(&hidden_one_chat.id).unwrap();
        let hidden_two_parent = shared
            .library
            .create_session(Some(&hidden_two.id), Some("Hidden parent chat"))
            .unwrap();
        let history = json!({"version":1,"summary":{"text":"prior","through":1,"compressions":1},"turns":[{"prompt":"old","model":"m","entries":[{"role":"assistant","text":"first tool","calls":[]}],"status":{"state":"complete"}},{"prompt":"new","model":"m","entries":[{"role":"assistant","text":"second round","calls":[]}],"status":{"state":"complete"}}]});
        mercury_engine::restore_conversation(&hidden_two_parent.directory, history).unwrap();
        let child = shared
            .library
            .branch_session(&hidden_two_parent.id, 1, None)
            .unwrap();
        shared
            .library
            .move_session(&child.id, Some(&visible.id))
            .unwrap();
        shared.library.touch_session(&child.id).unwrap();

        let identity = auth::mercury::VerifiedIdentity {
            issuer: "https://accounts.google.com".into(),
            subject: "separate-scopes-fixture".into(),
        };
        let catalog = shared
            .auth
            .teams
            .initialize(
                &identity.issuer,
                reliquary_governance::VerifiedIdentity::from_verified_claims(
                    &identity.issuer,
                    "owner-fixture",
                ),
            )
            .unwrap();
        let owner = catalog.trusted_recovery_actor().unwrap();
        let member = MemberId::new();
        // Visible: project + session views. VisibleTwo: project view only
        // (its chats must not count in discovery). HiddenOne: session view
        // only (its project must not show, and its chats must not fall into
        // Home). HiddenTwo: registered scope, no role at all. The view-only
        // roles omit `Access`, which would also grant session views.
        let specs: Vec<(&mercury_library::Project, Vec<Permission>)> = vec![
            (
                &visible,
                vec![
                    Permission::Access,
                    permission("view_project").unwrap(),
                    permission("view_session").unwrap(),
                ],
            ),
            (&visible_two, vec![permission("view_project").unwrap()]),
            (&hidden_one, vec![permission("view_session").unwrap()]),
        ];
        let mut changes = vec![
            PolicyChange::AddMember {
                member,
                source: MembershipSource::Teams,
                identity: identity.policy_binding(),
            },
        ];
        for (project, permissions) in &specs {
            let scope = resource_scope(catalog.profile(), ScopeKind::Project, &project.id);
            let role = RoleId::new();
            changes.push(PolicyChange::SetScope {
                scope,
                definition: ScopeDefinition {
                    name: project.name.clone(),
                    kind: ScopeKind::Project,
                    rels: Default::default(),
                },
            });
            changes.push(PolicyChange::CreateRole {
                role,
                definition: RoleDefinition {
                    name: format!("{} viewer", project.name),
                    tier: 0,
                    permissions: permissions.iter().cloned().collect(),
                    scopes: [scope].into(),
                },
            });
            changes.push(PolicyChange::AssignRole(Assignment {
                member,
                role,
                scope,
            }));
        }
        changes.push(PolicyChange::SetScope {
            scope: resource_scope(catalog.profile(), ScopeKind::Project, &hidden_two.id),
            definition: ScopeDefinition {
                name: "HiddenTwo".into(),
                kind: ScopeKind::Project,
                rels: Default::default(),
            },
        });
        changes.push(PolicyChange::SetTeamsEnabled(true));
        catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes,
                },
            )
            .unwrap();
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        };
        let local_peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: true,
            provider_admin: true,
            verified_identity: None,
            member: None,
            principal: None,
            allow_unattached: false,
        };

        // Tree: the session-view-only project's chat is dropped entirely
        // (never re-bucketed to Home), the no-access parent stays hidden
        // even as the visible child's parent id, and no Home node appears.
        let tree = shared
            .dispatch("projects.tree", &json!({}), &peer)
            .await
            .unwrap();
        let text = tree.to_string();
        assert!(!text.contains(&hidden_one.id), "hidden project leaked");
        assert!(!text.contains(&hidden_one_chat.id), "hidden chat leaked");
        assert!(!text.contains("Hidden one chat"), "tree mismatch");
        assert!(!text.contains(&hidden_two_parent.id), "parent leaked");
        assert!(!text.contains(&visible_two_chat.id), "tree mismatch");
        assert!(
            tree["projects"]
                .as_array()
                .unwrap()
                .iter()
                .all(|node| node["isNoProject"] != json!(true)),
            "no Home bucket may appear"
        );
        let scoped = tree["scoped_session_ids"].as_array().unwrap();
        assert_eq!(scoped.len(), 2, "tree mismatch");
        assert!(scoped.iter().any(|id| id == &json!(visible_chat.id)));
        assert!(scoped.iter().any(|id| id == &json!(child.id)));
        let visible_node = tree["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == json!(visible.id))
            .expect("visible node")
            .clone();
        let child_row = visible_node["previewSessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!(child.id))
            .expect("visible child row")
            .clone();
        assert_eq!(child_row["parent_session_id"], json!(null));

        // The local peer still sees the true parent id.
        let local_tree = shared
            .dispatch("projects.tree", &json!({}), &local_peer)
            .await
            .unwrap();
        let local_visible = local_tree["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == json!(visible.id))
            .expect("visible node")
            .clone();
        let local_child_row = local_visible["previewSessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!(child.id))
            .expect("visible child row")
            .clone();
        assert_eq!(
            local_child_row["parent_session_id"],
            json!(hidden_two_parent.id)
        );

        // Discovery counts only session-viewable chats: VisibleTwo shows as
        // a repo with zero sessions, Visible counts both of its chats.
        let discovered = shared
            .dispatch("projects.discover_repos", &json!({}), &peer)
            .await
            .unwrap();
        let text = discovered.to_string();
        assert!(!text.contains("HiddenOne"), "discovered mismatch");
        assert!(!text.contains("HiddenTwo"), "discovered mismatch");
        let rows = discovered["repos"].as_array().unwrap();
        let row_ending = |suffix: &str| {
            rows.iter()
                .find(|row| {
                    row["root"]
                        .as_str()
                        .is_some_and(|root| root.ends_with(suffix))
                })
                .unwrap_or_else(|| panic!("no repo row ending in the expected suffix"))
                .clone()
        };
        let visible_two_row = row_ending("VisibleTwo");
        assert_eq!(visible_two_row["sessions"], json!(0));
        assert_eq!(visible_two_row["last_active"].as_f64(), Some(0.0));
        assert_eq!(row_ending("Visible")["sessions"], json!(2));

        // for_cwd resolves to the deepest matching project (HiddenTwo, which
        // this member cannot view) even though Visible owns a longer folder.
        assert!(
            shared
                .dispatch("projects.for_cwd", &json!({"cwd":cwd_rank}), &peer)
                .await
                .is_err(),
            "member for_cwd under the hidden deep project must be denied"
        );
        let local_found = shared
            .dispatch("projects.for_cwd", &json!({"cwd":cwd_rank}), &local_peer)
            .await
            .unwrap();
        assert_eq!(local_found["project"]["id"], json!(hidden_two.id));
        drop(shared);
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn foreign_session_verbs_have_no_member_profile_read() {
        // Foreign Claude Code/Codex discovery reads host files outside every
        // profile scope; members are refused list, preview, and import at
        // the profile-read gate (all three are additionally PRIVATE-gated).
        for method in ["session.foreign.list", "session.foreign.preview", "session.foreign.import"] {
            assert!(!member_profile_read(method), "{method} must stay member-refused");
            let operation = actions::classify(method, &json!({})).unwrap();
            assert_eq!(operation.target, Target::Profile, "{method}");
        }
    }

    #[tokio::test]
    async fn foreign_imported_session_is_hidden_from_general_member() {
        use reliquary_governance::{Assignment, MembershipSource};
        let home = tempfile::tempdir().unwrap();
        let mut config = GatewayConfig::new(
            home.path().join("data"),
            Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "fixture".into(),
                api_key: String::new(),
                ..Default::default()
            },
        );
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let identity = auth::mercury::VerifiedIdentity {
            issuer: "https://accounts.google.com".into(),
            subject: "foreign-visibility-fixture".into(),
        };
        let catalog = shared
            .auth
            .teams
            .initialize(
                &identity.issuer,
                reliquary_governance::VerifiedIdentity::from_verified_claims(
                    &identity.issuer,
                    "owner-fixture",
                ),
            )
            .unwrap();
        let owner = catalog.trusted_recovery_actor().unwrap();
        let scope = general_scope(catalog.profile());
        let member = MemberId::new();
        let role = RoleId::new();
        catalog
            .apply(
                &owner,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::AddMember {
                            member,
                            source: MembershipSource::Teams,
                            identity: identity.policy_binding(),
                        },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "General viewer".into(),
                                tier: 0,
                                permissions: [
                                    Permission::Access,
                                    permission("view_session").unwrap(),
                                ]
                                .into(),
                                scopes: [scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(Assignment {
                            member,
                            role,
                            scope,
                        }),
                        PolicyChange::SetTeamsEnabled(true),
                    ],
                },
            )
            .unwrap();
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
            member: Some(actor.clone()),
            principal: None,
            allow_unattached: false,
        };
        // A general member with view_session reads an ordinary chat…
        let ordinary = shared
            .library
            .create_session(None, Some("Ordinary chat"))
            .unwrap();
        assert_eq!(ordinary.member_readable, Some(true));
        assert!(shared.member_views_session(&actor, &ordinary));
        // …but not a host-owned imported transcript, through the same gate
        // `session.history` authorizes against.
        let mut history = mercury_engine::History::default();
        history.turns.push(mercury_engine::Turn {
            attachments: vec![],
            prompt: "imported prompt".into(),
            context: String::new(),
            model: "imported-foreign".into(),
            entries: vec![mercury_engine::Entry::Assistant {
                continuation: None,
                text: "imported reply".into(),
                calls: vec![],
            }],
            status: mercury_engine::Status::Complete,
            message_times: vec![None, None],
        });
        let imported = shared
            .library
            .create_background_session_with_member_readable(
                "Imported chat",
                "foreign-session:test:visibility",
                false,
                |summary| mercury_engine::create_conversation(&summary.directory, &history),
            )
            .unwrap();
        assert_eq!(imported.member_readable, Some(false));
        assert!(!shared.member_views_session(&actor, &imported));
        assert!(
            shared
                .dispatch("session.history", &json!({"session_id": imported.id}), &peer)
                .await
                .is_err(),
            "the general member must not read the imported transcript"
        );
        // The owner (no member actor) still reads it.
        let owner_peer = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: true,
            provider_admin: false,
            verified_identity: None,
            member: None,
            principal: None,
            allow_unattached: false,
        };
        let seen = shared
            .dispatch("session.history", &json!({"session_id": imported.id}), &owner_peer)
            .await
            .unwrap();
        let messages = seen["messages"].as_array().unwrap();
        assert!(
            messages.iter().any(|message| message["content"].as_str().is_some_and(|text| text.contains("imported prompt"))),
            "owner history must carry the imported turn: {seen}"
        );
        drop(shared);
        gateway.shutdown().await.unwrap();
    }
