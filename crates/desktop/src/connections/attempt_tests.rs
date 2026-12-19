use super::*;
use crate::gateway_oauth::PendingSignIn;
use crate::interaction_tests::isolated_ui_test;
use crate::remote::Route;
use crate::ssh_tunnel::Tunnel;
use std::sync::Arc;

const URL: &str = "https://shared.example";

fn sign_in(root: &Path, state: &mut State) -> Action {
    let attempt = state.start_attempt(root);
    state.signing_in = true;
    state.selected_mode = Mode::Remote;
    state.draft_url = URL.into();
    Action::GatewaySignedIn(attempt, URL.into(), Ok(PendingSignIn::fixture(root, URL)))
}

fn ssh(profile: &str) -> Ssh {
    Ssh {
        host: "same-alias".into(),
        profile: profile.into(),
        ..Default::default()
    }
}

fn connect(root: &Path, state: &mut State, target: Ssh) -> Action {
    let attempt = state.start_attempt(root);
    state.connecting = true;
    state.selected_mode = Mode::Ssh;
    state.draft_ssh = target.clone();
    Action::SshConnected(
        attempt,
        Ok(Tunnel::fixture("http://127.0.0.1:3012", target)),
    )
}

#[test]
fn browser_results_are_bound_to_the_store_target_and_previous_credential() {
    let one = tempfile::tempdir().unwrap();
    let two = tempfile::tempdir().unwrap();
    let pending = PendingSignIn::fixture(one.path(), URL);
    assert_eq!(format!("{pending:?}"), "PendingSignIn([redacted])");
    assert!(pending.save(two.path(), URL).is_err());
    assert!(pending.save(one.path(), "https://other.example").is_err());
    assert_eq!(gateway_oauth::status(one.path(), URL), Status::SignedOut);
    assert_eq!(gateway_oauth::status(two.path(), URL), Status::SignedOut);
    pending.save(one.path(), &format!("{URL}/")).unwrap();
    let first = gateway_oauth::view_identity(one.path(), URL).unwrap();
    let stale = PendingSignIn::fixture(one.path(), URL);
    PendingSignIn::fixture(one.path(), URL)
        .save(one.path(), URL)
        .unwrap();
    let latest = gateway_oauth::view_identity(one.path(), URL).unwrap();
    assert_ne!(first, latest);
    assert!(stale.save(one.path(), URL).is_err());
    assert_eq!(
        gateway_oauth::view_identity(one.path(), URL).unwrap(),
        latest
    );
    assert_eq!(gateway_oauth::status(two.path(), URL), Status::SignedOut);
}

#[test]
fn an_identical_route_in_another_store_cannot_reuse_the_previous_connection() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let one = tempfile::tempdir().unwrap();
        let two = app.library.as_ref().unwrap().root().to_owned();
        let a = app.pooled_gateway(one.path().to_owned(), Route::Local);
        let b = app.pooled_gateway(two.clone(), Route::Local);
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(b.matches(&two, &Route::Local));
        assert!(Arc::ptr_eq(&b, &app.pooled_gateway(two, Route::Local)));
    });
}

#[test]
fn late_success_and_sign_out_cannot_evict_the_selected_stores_connection_or_token() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let first = tempfile::tempdir().unwrap();
        let other = app.library.as_ref().unwrap().root().to_owned();
        let mut original = State::load(first.path());
        let old = sign_in(first.path(), &mut original);
        save_token(&other, URL, "other-fixture").unwrap();
        let route = Route::remote(&other, URL, "").unwrap();
        let connection = app.pooled_gateway(other.clone(), route.clone());
        let current = sign_in(&other, &mut app.connections);
        let binding = route.view_key().unwrap();
        for action in [
            old,
            Action::GatewaySignedOut(first.path().to_owned(), URL.into(), Ok(())),
            Action::ConnectedSaved(
                first.path().to_owned(),
                "same".into(),
                binding,
                Err("expired".into()),
            ),
        ] {
            let _ = app.update_message(Message::Connection(action));
            assert!(Arc::ptr_eq(
                &connection,
                app.gateway_pool.get(&route).unwrap()
            ));
            assert_eq!(saved_token(&other, URL).unwrap(), "other-fixture");
            assert!(app.connections.signing_in);
            assert_eq!(gateway_oauth::status(&other, URL), Status::SignedOut);
        }
        assert_eq!(gateway_oauth::status(first.path(), URL), Status::SignedOut);
        let _ = app.update_message(Message::Connection(current));
        assert!(!app.connections.signing_in);
        assert_eq!(gateway_oauth::status(&other, URL), Status::SignedIn);
        assert!(saved_token(&other, URL).unwrap().is_empty());
        assert!(!app.gateway_pool.contains_key(&route));
        assert_eq!(State::load(&other).config.url, URL);
    });
}

#[test]
fn a_cancelled_or_superseded_exchange_cannot_publish_to_the_same_store() {
    let owner = tempfile::tempdir().unwrap();
    let root = owner.path();
    let mut state = State::load(root);
    let old = sign_in(root, &mut state);
    let current = sign_in(root, &mut state);
    assert!(state.accept_reply(Some(root), old).is_none());
    state.signing_in = false;
    assert!(state.accept_reply(Some(root), current.clone()).is_none());
    state.signing_in = true;
    state.draft_url = "https://different.example".into();
    assert!(state.accept_reply(Some(root), current.clone()).is_none());
    state.draft_url = URL.into();
    assert!(state.accept_reply(None, current.clone()).is_none());
    assert_eq!(gateway_oauth::status(root, URL), Status::SignedOut);

    // Another window completed its own exchange with this gateway first.
    PendingSignIn::fixture(root, URL).save(root, URL).unwrap();
    let before = gateway_oauth::view_identity(root, URL).unwrap();
    let result = state.accept_reply(Some(root), current).unwrap();
    assert!(!state.switches_gateway(&result));
    assert!(matches!(result, Action::GatewaySignedIn(_, _, Err(_))));
    assert_eq!(gateway_oauth::view_identity(root, URL).unwrap(), before);
}

#[test]
fn changing_the_selected_gateway_during_browser_approval_discards_the_reply() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let work = app.update_message(Message::Connection(Action::GatewaySignIn(URL.into())));
        let id = app.connections.route_attempt.as_ref().unwrap().0;
        assert!(app.connections.signing_in);
        drop(work);
        let pending = PendingSignIn::fixture(&root, URL);
        let _ = app.update_message(Message::Connection(Action::Mode(Mode::Local)));
        let _ = app.update_message(Message::Connection(Action::GatewaySignedIn(
            id,
            URL.into(),
            Ok(pending),
        )));
        assert_eq!(gateway_oauth::status(&root, URL), Status::SignedOut);
        assert_eq!(app.connections.config.mode, Mode::Local);
        assert!(!app.connections.signing_in);
    });
}

#[test]
fn switching_stores_or_profiles_discards_a_late_tunnel_even_when_ssh_names_match() {
    let one = tempfile::tempdir().unwrap();
    let two = tempfile::tempdir().unwrap();
    let mut state = State::load(one.path());
    let old = connect(one.path(), &mut state, ssh("one"));
    assert!(state.accept_reply(Some(two.path()), old.clone()).is_none());
    assert!(state.accept_reply(None, old.clone()).is_none());
    state.draft_ssh = ssh("two");
    assert!(state.accept_reply(Some(one.path()), old.clone()).is_none());
    let fresh = connect(two.path(), &mut state, ssh("two"));
    state.connecting = false;
    assert!(
        state
            .accept_reply(Some(two.path()), fresh.clone())
            .is_none()
    );
    state.connecting = true;
    assert!(state.accept_reply(Some(two.path()), old).is_none());
    assert!(
        state
            .accept_reply(Some(two.path()), fresh.clone())
            .is_some()
    );
    state.select_mode(two.path(), Mode::Local);
    assert!(state.accept_reply(Some(two.path()), fresh).is_none());
}
