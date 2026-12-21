//! The composer's interrupt send: the turn it names, what it keeps until the gateway has
//! stored it, and the identity a retry after a lost acknowledgement reuses.
use super::*;
use iced::futures::StreamExt;

/// The app attached to a live local gateway, with `text` typed and `file` (when given) in the
/// draft. The submit itself is never drained: the params it would send are what these fixtures
/// assert, so no provider has to answer.
async fn attach(
    app: &mut Mercury,
    text: &str,
    file: Option<&str>,
) -> (Arc<remote::Connection>, mercury_gateway::GatewayHost) {
    let library = app.library.as_ref().unwrap().clone();
    let root = library.root().to_owned();
    let host = mercury_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    host.start_profile(mercury_gateway::GatewayConfig::new(root.clone(), app.config.clone())).await.unwrap();
    let conn = remote::Connection::new(root, remote::Route::Local, app.config.clone());
    let created = conn.request("session.create", json!({})).await.unwrap();
    let id = created["session_id"].as_str().unwrap().to_owned();
    let session = library.session(&id).unwrap();
    app.chat = View::default();
    app.chat.connection = Some(conn.clone());
    app.chat.sid = Some(id);
    app.chat.ready = true;
    app.current = Some(session.clone());
    app.composer = text_editor::Content::with_text(text);
    if let Some(name) = file {
        let attached = mercury_engine::Attachment::capture_bytes(&session.directory, name.into(), b"hello").unwrap();
        app.draft_files.replace(&session.directory, vec![attached]).unwrap();
        app.save_draft().unwrap();
    }
    (conn, host)
}

#[test]
fn an_interrupting_send_names_the_running_turn_and_never_queues() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let task = app.update(Message::Submit(Delivery::Interrupt));
            let pending = app.chat.pending.as_ref().expect("the interrupt is journaled like any send");
            assert_eq!(pending.params["interrupt_admission_id"], json!("turn-one"));
            assert_eq!(pending.params["text"], json!("replace this"));
            assert_eq!(pending.params["attachments"][0]["name"], json!("layout.txt"));
            assert!(pending.params.get("queued").is_none(),
                "an interrupting send is a replacement, never one more queued batch member");
            // The reply is untouched until the gateway has stored the send.
            assert!(app.running);
            assert!(!app.stopping);
            assert_eq!(app.composer.text().trim(), "replace this");
            assert_eq!(app.draft_files.files.len(), 1);

            // The journal keeps the client's copy, without the server-only keys, so the queue flag
            // is only visible on the wire: a gateway refuses an interrupt that also asks to queue.
            let mut stream = iced_runtime::task::into_stream(task).unwrap();
            let sent = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action
                        && let Message::Gateway(_, remote::Update::Submitted(_, result)) = &message {
                        return result.clone();
                    }
                }
                panic!("the interrupt produced no submission response");
            }).await.unwrap();
            assert!(sent.is_ok(), "an interrupt is admitted on its own, never as a queued send: {sent:?}");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn only_a_running_ordinary_send_joins_the_queue() {
    assert!(queue_flag(true, None), "a running ordinary send waits behind the reply");
    assert!(!queue_flag(false, None), "an idle send runs now");
    assert!(!queue_flag(true, Some("turn-one")), "a replacement never queues behind the turn it replaces");
    assert!(!queue_flag(false, Some("turn-one")));
}

#[test]
fn an_interrupting_send_reuses_its_submission_identity_after_a_lost_acknowledgement() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());
            let _first = app.update(Message::Submit(Delivery::Interrupt));
            let first = app.chat.pending.as_ref().unwrap().id.clone();

            // The acknowledgement never arrived and the replacement turn streams now. The retry
            // keeps the turn the lost submission interrupted, so replaying its receipt cannot
            // stop the replacement.
            app.chat.submitting = false;
            app.chat.active_admission = Some("turn-two".into());
            let _retry = app.update(Message::Submit(Delivery::Interrupt));
            let retried = app.chat.pending.as_ref().unwrap();
            assert_eq!(retried.id, first, "the retry is the same submission");
            assert_eq!(retried.params["interrupt_admission_id"], json!("turn-one"),
                "the retry names the original turn, never its replacement");

            // Another origin replays an old turn, so it never inherits this send's identity.
            app.chat.submitting = false;
            app.chat.pending.as_mut().unwrap().origin = Origin::Transcript;
            let _resend = app.update(Message::Submit(Delivery::Interrupt));
            assert_ne!(app.chat.pending.as_ref().unwrap().id, first);

            // Other words are another submission, not a retry of this one.
            app.composer = text_editor::Content::with_text("something else");
            app.chat.submitting = false;
            let _other = app.update(Message::Submit(Delivery::Interrupt));
            assert_ne!(app.chat.pending.as_ref().unwrap().id, first);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_lost_acknowledgement_keeps_a_queued_send_from_switching_to_send_now() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "keep this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _queued = app.update(Message::Submit(Delivery::Queue));
            let first_id = app.chat.pending.as_ref().expect("the queued send is journaled").id.clone();
            let first_params = app.chat.pending.as_ref().unwrap().params.clone();
            assert!(!app.chat.pending.as_ref().unwrap().interrupts(), "the first send queued behind the reply");
            app.chat.submitting = false; // the acknowledgement was lost; the outcome is unknown

            let _switch = app.update(Message::Submit(Delivery::Interrupt));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_eq!(pending.id, first_id, "the uncertain submission keeps its identity");
            assert_eq!(pending.params, first_params, "and the action it was sent with");
            assert!(!pending.interrupts(), "Send now does not repurpose a queued submission");
            assert_eq!(app.draft_files.files.len(), 1, "its attachment stays with it");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("Your last message is still being confirmed. Retry it, or edit it to send something new.")));

            // The original action still reconciles: retrying it replays the same submission.
            let _retry = app.update(Message::Submit(Delivery::Queue));
            assert_eq!(app.chat.pending.as_ref().unwrap().id, first_id, "retrying the original action keeps the id");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_lost_acknowledgement_keeps_send_now_from_switching_to_the_queue() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _now = app.update(Message::Submit(Delivery::Interrupt));
            let first_id = app.chat.pending.as_ref().unwrap().id.clone();
            let first_params = app.chat.pending.as_ref().unwrap().params.clone();
            assert!(app.chat.pending.as_ref().unwrap().interrupts(), "the first send was a replacement");
            app.chat.submitting = false; // lost acknowledgement

            let _switch = app.update(Message::Submit(Delivery::Queue));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_eq!(pending.id, first_id, "the uncertain replacement keeps its identity");
            assert_eq!(pending.params, first_params, "and the action it was sent with");
            assert!(pending.interrupts(), "Queue does not repurpose a replacement");
            assert_eq!(pending.params["interrupt_admission_id"], json!("turn-one"), "and its original target");
            assert_eq!(app.draft_files.files.len(), 1, "its attachment stays with it");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("Your last message is still being confirmed. Retry it, or edit it to send something new.")));
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_queued_retry_after_a_lost_acknowledgement_keeps_its_identity() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "queue me", None).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _first = app.update(Message::Submit(Delivery::Queue));
            let id = app.chat.pending.as_ref().unwrap().id.clone();
            app.chat.submitting = false;

            let _retry = app.update(Message::Submit(Delivery::Queue));
            assert_eq!(app.chat.pending.as_ref().unwrap().id, id, "an unchanged queued retry keeps its id");
            assert!(app.banner.is_none(), "the retry is not refused");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_edited_prompt_after_a_lost_acknowledgement_is_a_new_submission() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "keep this", None).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _queued = app.update(Message::Submit(Delivery::Queue));
            let first_id = app.chat.pending.as_ref().unwrap().id.clone();
            app.chat.submitting = false;

            // Different words are a different submission, so switching mode is allowed for them.
            app.composer = text_editor::Content::with_text("different words");
            let _edited = app.update(Message::Submit(Delivery::Interrupt));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_ne!(pending.id, first_id, "an edited prompt is a new submission");
            assert!(pending.interrupts(), "and it carries the replacement it names");
            assert_eq!(pending.params["interrupt_admission_id"], json!("turn-one"));
            assert_eq!(pending.params["text"], json!("different words"));
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_interrupting_send_is_an_ordinary_send_when_no_turn_is_running() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "just send this", None).await;
            app.running = false;
            app.chat.active_admission = Some("turn-one".into());

            let _task = app.submit_gateway_interrupt("just send this".into());
            let pending = app.chat.pending.as_ref().expect("an idle send is still a send");
            assert!(pending.params.get("interrupt_admission_id").is_none(), "{:?}", pending.params);
            assert!(pending.params.get("queued").is_none(), "{:?}", pending.params);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_interrupting_send_waits_for_a_loading_attachment() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", None).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());
            // The admission carries finished files only, so a loading one would be left behind.
            app.draft_files.pending = 1;
            let _task = app.update(Message::Submit(Delivery::Interrupt));
            assert!(app.chat.pending.is_none(), "the interrupt waits for its attachment");
            assert!(app.running, "and the reply keeps running");
            assert_eq!(format!("{:?}", Message::Submit(Delivery::Interrupt)), "Submit(Interrupt)");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_idle_slash_command_stays_local_instead_of_becoming_a_prompt() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "/help", None).await;
            app.running = false;

            let _task = app.update(Message::Submit(Delivery::Interrupt));
            assert!(app.chat.pending.is_none(),
                "an idle /help is answered here, never sent to a provider");
            assert_eq!(app.composer.text().trim(), "/", "the command leaves the composer answered");

            // The alias `/compact` resolves to `/compress` and must stay local the same way.
            app.composer = text_editor::Content::with_text("/compact");
            let _task = app.update(Message::Submit(Delivery::Interrupt));
            assert!(app.chat.pending.is_none(),
                "an idle /compact is answered here, never sent to a provider");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_idle_interrupt_holds_a_starter_prompt_instead_of_sending_it() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.artwork = Some(crate::shell_art::Artwork::Ascend);
        let _ = app.update(Message::Onboarding(crate::onboarding::Action::Close));
        app.config = app.portal_config();
        app.portal_connected = false;
        app.free_tier.status = None;
        assert!(crate::starter::sign_up_required(&app), "the fixture starts signed out");
        app.composer = text_editor::Content::with_text("Plan my week");

        let _task = app.update(Message::Submit(Delivery::Interrupt));
        assert_eq!(app.starter.held.as_deref(), Some("Plan my week"),
            "an idle interrupt holds the prompt for sign-up instead of sending it");
        assert!(app.chat.pending.is_none(), "nothing is sent while sign-up is pending");
        assert!(app.composer.text().trim().is_empty(), "the held prompt leaves the composer");
    });
}

#[test]
fn a_snapshot_names_the_turn_an_interrupt_would_replace() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = app.gateway_update(remote::Update::snapshot(json!({
            "messages":[],
            "info":{},
            "running":true,
            "pending":[{"admission_id":"turn-started","status":"started","text":"slow","turn_index":0}]
        })));
        assert_eq!(app.chat.active_admission.as_deref(), Some("turn-started"));
        assert!(app.chat.pending_queue.iter().all(|entry| entry.id != "turn-started"),
            "the started turn is not a queued row");

        let _ = app.gateway_update(remote::Update::snapshot(json!({
            "messages":[], "info":{}, "running":false, "pending":[]
        })));
        assert_eq!(app.chat.active_admission, None, "a finished turn leaves nothing to replace");
    });
}

#[test]
fn a_lost_connection_keeps_every_uncertain_submission() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", None).await;
            let root = app.library.as_ref().unwrap().root().to_owned();
            app.chat.connection = Some(remote::Connection::new(
                root,
                remote::Route::Remote {
                    origin: "http://127.0.0.1:9".into(), stock_base: None, profile: None,
                    token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
                },
                app.config.clone(),
            ));
            app.chat.pending = Some(PendingSubmission {
                id: "interrupt".into(),
                params: json!({"text":"replace this","interrupt_admission_id":"turn-one"}),
                origin: Origin::Composer,
            });
            app.chat.submitting = true;
            let _ = app.gateway_update(remote::Update::Offline("connection lost".into()));
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some("interrupt"),
                "the retry after a reconnect has to keep the interrupted send's identity");
            assert!(!app.chat.submitting, "an ordinary disconnect clears the in-flight marker so the retry can go out");

            app.chat.pending = Some(PendingSubmission {
                id: "ordinary".into(),
                params: json!({"text":"ordinary"}),
                origin: Origin::Composer,
            });
            app.chat.submitting = true;
            let _ = app.gateway_update(remote::Update::Offline("connection lost".into()));
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some("ordinary"),
                "a queued admission keeps its identity too: replaying it is what avoids a second turn");
            assert!(!app.chat.submitting, "and the in-flight marker is cleared for it as well");

            // A pause is a gateway restart with a hidden continuation still to come, so the
            // in-flight state stays as it was.
            app.chat.pending = Some(PendingSubmission {
                id: "paused".into(),
                params: json!({"text":"waiting"}),
                origin: Origin::Composer,
            });
            app.chat.pause.completed(true, Some(1));
            assert!(app.chat.pause.active(), "the fixture stands in an active pause");
            app.chat.submitting = true;
            let _ = app.gateway_update(remote::Update::Offline("restarting".into()));
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some("paused"),
                "a paused restart keeps the admission it is holding");
            assert!(app.chat.submitting, "and keeps its in-flight state across the restart");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_idle_alt_enter_retries_an_uncertain_interrupt_with_its_original_target() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _now = app.update(Message::Submit(Delivery::Interrupt));
            let first_id = app.chat.pending.as_ref().unwrap().id.clone();
            assert!(app.chat.pending.as_ref().unwrap().interrupts());
            app.chat.submitting = false; // the acknowledgement was lost

            // The interrupted turn finished before the retry: the chat is idle now.
            let _idle = app.gateway_update(remote::Update::snapshot(json!(
                {"messages":[],"info":{},"running":false,"pending":[]})));
            assert!(!app.running, "the snapshot leaves the chat idle");

            // Alt+Enter in an idle chat goes through the ordinary send; that is the same draft as
            // the uncertain interrupt, so it goes back out as that interrupt, with its target.
            let _retry = app.update(Message::Submit(Delivery::Interrupt));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_eq!(pending.id, first_id, "the uncertain interrupt keeps its identity");
            assert_eq!(pending.params["interrupt_admission_id"], json!("turn-one"), "and its original target");
            assert_eq!(app.draft_files.files.len(), 1, "its attachment stays with it");
            assert!(app.banner.is_none(), "the retry is not refused as a mode switch");

            // While still idle, editing that draft must not carry the old interrupt into a new send.
            app.chat.submitting = false;
            app.composer = text_editor::Content::with_text("a different question");
            let _edited = app.update(Message::Submit(Delivery::Interrupt));
            let edited = app.chat.pending.as_ref().unwrap();
            assert_ne!(edited.id, first_id);
            assert_eq!(edited.params["text"], "a different question");
            assert!(!edited.interrupts(), "the new send must not target the finished turn");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_queued_send_keeps_its_identity_across_offline_and_reconnect() {
    use axum::{Json, Router, extract::WebSocketUpgrade, routing::{get, post}};
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let router = Router::new()
                    .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
                    .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                        ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                            while socket.recv().await.is_some() {}
                        })
                    }));
                axum::serve(listener, router).await.unwrap();
            });
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            connections::save_test_token(&root, &origin, "fixture").unwrap();
            app.connections.config.mode = connections::Mode::Remote;
            app.connections.config.url.clone_from(&origin);
            app.refresh_gateway_route();
            let connection = app.chat.connection().unwrap();
            assert!(!connection.is_stock(), "the fixture gateway is a Mercury gateway");
            connection.connect().await.unwrap();
            let route = connection.route.clone();
            let key = connection.route.view_key().unwrap();
            let summary = remote::remote_summary(&root, &key, &json!({"id":"unsent","title":"Unsent chat"})).unwrap();
            app.open_gateway_chat(summary);
            app.chat.ready = true;
            let session = app.current.clone().expect("the chat is open");
            app.composer = text_editor::Content::with_text("keep this");
            let file = mercury_engine::Attachment::capture_bytes(&session.directory, "layout.txt".into(), b"grid").unwrap();
            app.draft_files.replace(&session.directory, vec![file]).unwrap();
            app.save_draft().unwrap();
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _queued = app.update(Message::Submit(Delivery::Queue));
            let first_id = app.chat.pending.as_ref().expect("the queued send is journaled").id.clone();
            assert_eq!(app.chat.pending.as_ref().unwrap().params["attachments"][0]["name"], json!("layout.txt"));
            app.chat.submitting = false; // accepted, but the reply never arrived

            // The gateway drops: the chat goes offline with its draft saved on disk.
            connection.close();
            let _gone = app.gateway_update(remote::Update::Offline("connection lost".into()));
            assert!(!app.chat.connected(), "the connection is down");
            assert_eq!(app.chat.pending.as_ref().map(|p| p.id.clone()), Some(first_id.clone()),
                "the queued admission keeps its identity across the drop");
            assert!(app.composer.text().trim().is_empty(), "the offline transition empties the composer");

            // The same chat is reachable again: a new socket, and the draft comes back from disk.
            let again = remote::Connection::new(root.clone(), route.clone(), app.config.clone());
            again.connect().await.unwrap();
            app.chat.connection = Some(again.clone());
            assert!(app.chat.connected(), "the chat is connected again");
            let _back = app.gateway_update(remote::Update::snapshot(json!(
                {"messages":[],"info":{},"running":true,"pending":[]})));
            assert_eq!(app.composer.text().trim(), "keep this", "the draft is back");
            assert_eq!(app.draft_files.files.len(), 1, "with its attachment");
            assert_eq!(app.chat.pending.as_ref().map(|p| p.id.clone()), Some(first_id.clone()),
                "the restore does not drop the admission");
            // The snapshot names no started admission, so Send now has nothing it could stop: it
            // is refused with feedback and keeps the draft, the file and the uncertain receipt.
            assert!(!app.can_interrupt(), "a reply without a started admission cannot be interrupted");
            let _switch = app.update(Message::Submit(Delivery::Interrupt));
            assert!(!app.chat.submitting, "Send now does not fall back to retrying the queue");
            assert_eq!(app.chat.pending.as_ref().unwrap().id, first_id, "no second identity");
            assert!(!app.chat.pending.as_ref().unwrap().interrupts(), "the queued submission is not repurposed");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("This reply cannot be interrupted. Wait for it to finish, or queue the message.")));
            assert_eq!(app.composer.text().trim(), "keep this", "the draft stays");
            assert_eq!(app.draft_files.files.len(), 1, "and its attachment");

            // The unchanged retry replays the queued admission instead of minting a second one.
            let _retry = app.update(Message::Submit(Delivery::Queue));
            let pending = app.chat.pending.as_ref().unwrap();
            assert_eq!(pending.id, first_id, "the retry replays the queued admission");
            assert_eq!(pending.params["attachments"][0]["name"], json!("layout.txt"), "with its attachment");
            connection.close();
            again.close();
            server.abort();
        });
    });
}

#[test]
fn a_refused_interrupt_keeps_the_reply_draft_and_files() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", None).await;
            // An image on a model that cannot read one is refused while the reply runs.
            let directory = app.current.as_ref().unwrap().directory.clone();
            let png = [0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
            let image = mercury_engine::Attachment::capture_bytes(&directory, "shot.png".into(), &png[..]).unwrap();
            app.draft_files.replace(&directory, vec![image.clone()]).unwrap();
            app.save_draft().unwrap();
            app.config.base_url = "http://127.0.0.1:9/v1".into();
            app.config.model = "fixture".into();
            let model = mercury_engine::models::Model { id: app.config.model.clone(), supports_vision: Some(false), ..Default::default() };
            app.models = models::State::default();
            let request = app.catalog_request();
            let endpoint = app.config.base_url.clone();
            let _ = app.update(Message::Models(models::Action::Loaded(request, Ok((endpoint, vec![model])))));
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let task = app.update(Message::Submit(Delivery::Interrupt));
            let mut stream = iced_runtime::task::into_stream(task).unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action
                        && let Message::Gateway(_, remote::Update::Submitted(_, result)) = &message
                    {
                        let result = result.clone();
                        let _ = app.update(message);
                        return result;
                    }
                }
                panic!("the refused interrupt produced no submission response");
            }).await.unwrap();
            assert!(result.as_ref().unwrap_err().contains("does not support image attachments"), "{result:?}");
            // The reply, its draft and its file are still here for another try.
            assert!(app.running);
            assert!(!app.stopping);
            assert_eq!(app.composer.text().trim(), "replace this");
            assert_eq!(app.draft_files.files, vec![image]);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn the_composer_offers_send_now_only_while_a_reply_can_be_replaced() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let label = crate::tr_format!("Send now", "立即发送", "立即傳送");
        let texts = |app: &Mercury, payload: bool, show_stop: bool| {
            crate::interaction_tests::element_texts(
                app.portal_composer(iced::widget::Space::new().into(), payload, show_stop))
        };
        app.chat.connection = Some(remote::Connection::new(root.clone(), remote::Route::Local, app.config.clone()));
        app.running = true;
        app.chat.active_admission = Some("turn-one".into());
        assert!(texts(&app, true, false).iter().any(|text| text == &label),
            "a running reply with a started admission offers the interrupt beside Queue");
        let composer = app.portal_composer(iced::widget::Space::new().into(), true, false);
        assert!(matches!(crate::interaction_tests::click_label(composer, &label).as_slice(),
            [Message::Submit(Delivery::Interrupt)]), "Send now asks for an interrupting delivery");

        app.chat.active_admission = None;
        assert!(!texts(&app, true, false).iter().any(|text| text == &label),
            "without a started admission there is nothing an interrupt could stop");

        app.chat.active_admission = Some("turn-one".into());
        app.chat.connection = Some(remote::Connection::new(root.clone(), remote::Route::Remote {
            origin: "http://127.0.0.1:9".into(), stock_base: Some("http://127.0.0.1:9".into()), profile: None,
            token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
        }, app.config.clone()));
        assert!(!texts(&app, true, false).iter().any(|text| text == &label),
            "a stock gateway has no interrupting admission to offer");

        app.chat.connection = Some(remote::Connection::new(root, remote::Route::Local, app.config.clone()));
        app.running = false;
        assert!(!texts(&app, true, false).iter().any(|text| text == &label),
            "nothing is replaced while the chat is idle");
        app.running = true;
        assert!(!texts(&app, false, true).iter().any(|text| text == &label),
            "an empty draft has nothing to send now");
    });
}

#[test]
fn an_interrupt_without_a_started_admission_sends_nothing() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true; // a reply is streaming, but no admission has started yet

            assert!(!app.can_interrupt(), "a reply without an admission has nothing to stop");
            let _send = app.update(Message::Submit(Delivery::Interrupt));
            assert!(!app.chat.submitting, "Send now sends nothing when it cannot stop the reply");
            assert!(app.chat.pending.is_none(), "and journals no submission");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("This reply cannot be interrupted. Wait for it to finish, or queue the message.")));
            assert_eq!(app.composer.text().trim(), "replace this", "the draft stays");
            assert_eq!(app.draft_files.files.len(), 1, "and its attachment");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_stock_gateway_refuses_an_interrupt_and_keeps_the_draft() {
    use axum::{Json, Router, extract::WebSocketUpgrade, routing::{get, post}};
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let router = Router::new()
                    .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
                    .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                        ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                            while socket.recv().await.is_some() {}
                        })
                    }));
                axum::serve(listener, router).await.unwrap();
            });
            let (mut app, _boot) = Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            gateway_oauth::save_stock_fixture_login(&root, &origin);
            app.connections.config.mode = connections::Mode::Remote;
            app.connections.config.url.clone_from(&origin);
            app.refresh_gateway_route();
            let connection = app.chat.connection().unwrap();
            assert!(connection.is_stock(), "the fixture speaks the stock gateway's dialect");
            connection.connect().await.unwrap();
            let key = connection.route.view_key().unwrap();
            let summary = remote::remote_summary(&root, &key, &json!({"id":"stock","title":"Stock chat"})).unwrap();
            app.open_gateway_chat(summary);
            app.chat.ready = true;
            app.composer = text_editor::Content::with_text("replace this");
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            assert!(!app.can_interrupt(), "a stock gateway has no interrupting admission");
            let _send = app.update(Message::Submit(Delivery::Interrupt));
            assert!(!app.chat.submitting, "Send now sends nothing on a stock gateway");
            assert!(app.chat.pending.is_none(), "and never queues the send as a substitute");
            assert_eq!(app.banner.as_ref().map(|b| b.text.as_str()),
                Some(tr("This reply cannot be interrupted. Wait for it to finish, or queue the message.")));
            assert_eq!(app.composer.text().trim(), "replace this", "the draft stays");
            connection.close();
            server.abort();
        });
    });
}
