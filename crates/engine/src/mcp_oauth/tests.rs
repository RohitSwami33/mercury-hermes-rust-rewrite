use super::*;

#[tokio::test]
async fn mcp_oauth_requests_identify_mercury_and_refuse_redirects() {
    crate::accounts::tests::check_oauth_client(client().unwrap()).await;
}

use axum::{Json, Router, extract::Query, routing::{get, post}};

async fn token(data: &Path, server: &str, server_url: &str) -> Result<Option<String>> {
    Ok(authorization(data, data, server, server_url).await?.map(|grant| grant.bearer))
}
#[tokio::test]
async fn discovers_registers_signs_in_and_refreshes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let issuer = base.clone();
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({ let i = issuer.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
        .route("/.well-known/oauth-authorization-server", get({ let i = issuer.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }))
        .route("/token", post(|body: String| async move {
            let refresh = body.contains("grant_type=refresh_token");
            Json(json!({"access_token": if refresh { "fresh" } else { "first" },"refresh_token":"r-1","expires_in": if refresh { 3600 } else { 0 }}))
        }))
        .route("/authorize", get(|Query(q): Query<std::collections::HashMap<String, String>>| async move { assert_eq!(q["code_challenge_method"], "S256"); "ok" }))
        .layer(axum::middleware::from_fn({
            let requests = requests.clone();
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let requests = requests.clone();
                async move {
                    requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    next.run(request).await
                }
            }
        }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let data = tempfile::tempdir().unwrap();
    // The "browser": follow the authorize URL's redirect_uri with a code and the same state.
    let open = |authorize: &str| {
        let url = Url::parse(authorize).unwrap();
        let q = |k: &str| url.query_pairs().find(|(n, _)| n == k).unwrap().1.into_owned();
        let callback = format!("{}?code=abc&state={}", q("redirect_uri"), q("state"));
        std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(100)); let _ = reqwest::blocking_get(&callback); });
    };
    sign_in(data.path(), data.path(), "srv", &format!("{base}/mcp"), open).await.unwrap();
    let path = token_path(data.path(), "srv");
    let saved = std::fs::read(&path).unwrap();
    let before = requests.load(std::sync::atomic::Ordering::SeqCst);
    for fragment in ["#other", "#"] {
        assert!(sign_in(data.path(), data.path(), "srv", &format!("{base}/mcp{fragment}"), |_| {
            panic!("an invalid resource must fail before authorization");
        }).await.is_err());
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), before, "invalid resources must fail before discovery");
        assert_eq!(std::fs::read(&path).unwrap(), saved, "a rejected sign-in preserves the saved grant");
    }
    let original: Value = serde_json::from_str(&crate::secret::unseal(&std::fs::read_to_string(&path).unwrap()).unwrap()).unwrap();
    assert_eq!(original["server_url"], format!("{base}/mcp"), "sign-in records the URL the grant was granted for");
    let grant = authorization(data.path(), data.path(), "srv", &format!("{base}/mcp")).await.unwrap().unwrap();
    assert_eq!(grant.bearer, "fresh", "an expired token is refreshed");
    let refreshed: Value = serde_json::from_str(&crate::secret::unseal(&std::fs::read_to_string(&path).unwrap()).unwrap()).unwrap();
    assert_eq!(original["authorization_id"], refreshed["authorization_id"]);
    assert!(current_authorization(data.path(), "srv", &format!("{base}/mcp")).unwrap().is_some_and(|current| current == grant));
    sign_in(data.path(), data.path(), "srv", &format!("{base}/mcp"), open).await.unwrap();
    let replacement = authorization(data.path(), data.path(), "srv", &format!("{base}/mcp")).await.unwrap().unwrap();
    assert_ne!(grant.identity, replacement.identity, "explicit sign-in starts a new grant");
    std::fs::remove_file(path).unwrap();
    assert!(current_authorization(data.path(), "srv", &format!("{base}/mcp")).unwrap().is_none());
    assert_eq!(token(data.path(), "other", "https://other.example/mcp").await.unwrap(), None);

    // The sign-in window still belongs to the profile that opened it. A
    // callback after name reuse cannot even create the token lock file.
    let home = data.path().join("profiles/work");
    std::fs::create_dir_all(&home).unwrap();
    crate::profile_home::write_identity(&home).unwrap();
    let runtime = crate::plugins::PluginRuntime::new(home.clone(), None);
    let plugin = home.join("plugin-data/kit");
    let result = sign_in(runtime.as_ref(), &plugin, "srv", &format!("{base}/mcp"), |url| {
        let registry = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(data.path().join("profiles.lock")).unwrap();
        fs2::FileExt::try_lock_exclusive(&registry).expect("browser wait must leave the registry unlocked");
        crate::profile_home::write_identity(&home).unwrap();
        open(url);
    }).await;
    assert!(format!("{:#}", result.unwrap_err()).contains("created again"));
    assert!(!plugin.exists());
}

#[tokio::test]
async fn a_grant_is_not_used_for_a_server_url_it_was_not_granted_for() {
    let data = tempfile::tempdir().unwrap();
    let path = token_path(data.path(), "srv");
    let mut record = json!({"access_token": "a-one", "expires_at": now() + 3600, "authorization_id": "id-1",
        "resource": "https://mcp.example/mcp"});
    record["server_url"] = json!("https://mcp.example/mcp");
    save(&path, &record).unwrap();
    let grant = authorization(data.path(), data.path(), "srv", "https://MCP.Example:443/mcp/").await.unwrap()
        .expect("an equivalent origin keeps the grant");
    assert_eq!(grant.bearer, "a-one");
    assert!(current_authorization(data.path(), "srv", "https://MCP.Example:443/mcp/").unwrap().is_some_and(|current| current == grant));
    assert!(authorization(data.path(), data.path(), "srv", "https://moved.example/mcp").await.unwrap().is_none(),
        "a grant made at another URL is not attached to requests sent there");
    assert!(authorization(data.path(), data.path(), "srv", "https://mcp.example/other").await.unwrap().is_none());
    assert!(current_authorization(data.path(), "srv", "https://moved.example/mcp").unwrap().is_none());
    assert!(!grant_bound_to(data.path(), "srv", "https://moved.example/mcp"));
    assert!(grant_bound_to(data.path(), "srv", "https://mcp.example/mcp"));
}

#[tokio::test]
async fn a_grant_from_before_the_binding_migrates_at_an_equivalent_recorded_url() {
    let data = tempfile::tempdir().unwrap();
    let path = token_path(data.path(), "srv");
    let expiry = now() + 3600;
    save(&path, &json!({"access_token": "legacy", "expires_at": expiry, "authorization_id": "id-legacy",
        "resource": "https://mcp.example/mcp"})).unwrap();
    let first = authorization(data.path(), data.path(), "srv", "https://MCP.Example:443/mcp/").await.unwrap()
        .expect("a legacy grant stays usable at an equivalent recorded URL");
    assert_eq!(first.bearer, "legacy");
    let stamped: Value = serde_json::from_str(&crate::secret::unseal(std::fs::read_to_string(&path).unwrap().trim()).unwrap()).unwrap();
    assert_eq!(stamped["server_url"], "https://mcp.example/mcp", "the first use records the URL");
    assert_eq!(stamped["expires_at"].as_i64(), Some(expiry), "adoption keeps the recorded expiry");
    assert!(authorization(data.path(), data.path(), "srv", "https://other.example/mcp").await.unwrap().is_none(),
        "a URL change after adoption is caught");
}

#[tokio::test]
async fn a_legacy_grant_declines_a_changed_first_lookup_without_writing_or_refreshing() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route("/token", post({
        let calls = calls.clone();
        move || { calls.fetch_add(1, Ordering::SeqCst); async { Json(json!({"access_token":"fresh","expires_in":3600})) } }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let data = tempfile::tempdir().unwrap();
    let path = token_path(data.path(), "srv");
    let original = format!("{base}/mcp");
    let changed = format!("{base}/other");
    for expiry in [0, now() + 3600] {
        for (provenance, requested) in [
            (json!({"resource":original}), changed.as_str()),
            (json!({}), original.as_str()),
            (json!({"resource":"not a URL"}), original.as_str()),
            (json!({"resource":original,"server_url":null}), original.as_str()),
        ] {
            let mut record = json!({"access_token":"legacy","refresh_token":"fixture","expires_at":expiry,
                "authorization_id":"legacy-id","client_id":"fixture","token_endpoint":format!("{base}/token")});
            record.as_object_mut().unwrap().extend(provenance.as_object().unwrap().clone());
            save(&path, &record).unwrap();
            let before = std::fs::read(&path).unwrap();
            assert!(current_authorization(data.path(), "srv", requested).unwrap().is_none());
            assert!(!grant_bound_to(data.path(), "srv", requested));
            assert!(authorization(data.path(), data.path(), "srv", requested).await.unwrap().is_none());
            assert_eq!(std::fs::read(&path).unwrap(), before, "a refused migration leaves the grant untouched");
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    server.abort();
}

#[test]
fn a_corrupt_grant_is_not_reported_as_signed_in() {
    let data = tempfile::tempdir().unwrap();
    let path = token_path(data.path(), "srv");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "not a token record").unwrap();
    assert!(!grant_bound_to(data.path(), "srv", "https://mcp.example/mcp"));
}

#[test]
fn plugin_sign_in_requires_http_servers_and_a_matching_grant_for_each() {
    let profile = tempfile::tempdir().unwrap();
    let plugin = profile.path().join("plugins/kit");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("plugin.json"), r#"{"name":"kit"}"#).unwrap();
    let configure = |servers: Value| {
        std::fs::write(plugin.join("mcp.json"), json!({"mcpServers":servers}).to_string()).unwrap();
    };
    assert!(!crate::plugins::signed_in(profile.path(), "missing"));
    configure(json!({}));
    assert!(!crate::plugins::signed_in(profile.path(), "kit"));
    configure(json!({"local":{"type":"stdio","command":"unused-fixture"}}));
    assert!(!crate::plugins::signed_in(profile.path(), "kit"));
    let first = "https://mcp.example/first";
    let second = "https://mcp.example/second";
    configure(json!({"first":{"type":"streamable-http","url":first}}));
    assert!(!crate::plugins::signed_in(profile.path(), "kit"));
    let data = profile.path().join("plugin-data/kit");
    save(&token_path(&data, "first"), &json!({"access_token":"first", "server_url":first})).unwrap();
    assert!(crate::plugins::signed_in(profile.path(), "kit"));
    configure(json!({"first":{"type":"streamable-http","url":first},
        "second":{"type":"streamable-http","url":second}}));
    assert!(!crate::plugins::signed_in(profile.path(), "kit"), "one saved grant does not sign in every server");
    save(&token_path(&data, "second"), &json!({"access_token":"second", "server_url":second})).unwrap();
    assert!(crate::plugins::signed_in(profile.path(), "kit"));
    configure(json!({"first":{"type":"streamable-http","url":"https://moved.example/first"},
        "second":{"type":"streamable-http","url":second}}));
    assert!(!crate::plugins::signed_in(profile.path(), "kit"), "a URL edit cannot reuse the old sign-in");
}

#[test]
fn an_abandoned_sign_in_gives_up_at_its_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let started = std::time::Instant::now();
    let waiting = std::thread::spawn(move || wait_until(listener, "s", started + Duration::from_millis(300)));
    std::thread::sleep(Duration::from_secs(3));
    assert!(waiting.is_finished(), "nobody called back, so the wait must end");
    let error = waiting.join().unwrap().unwrap_err();
    assert!(error.to_string().contains("timed out"), "{error}");
}

#[tokio::test]
async fn a_refresh_reply_without_a_token_is_retried_next_time() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    let app = Router::new().route("/token", post(move || {
        let call = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async move { if call == 0 { Json(json!({"error": "try later"})) } else { Json(json!({"access_token": "fresh", "expires_in": 3600})) } }
    }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let data = tempfile::tempdir().unwrap();
    save(&token_path(data.path(), "srv"), &json!({"access_token": "old", "refresh_token": "r-1", "expires_at": 0,
        "client_id": "c-1", "token_endpoint": format!("{base}/token"), "resource": format!("{base}/mcp")})).unwrap();
    assert_eq!(token(data.path(), "srv", &format!("{base}/mcp")).await.unwrap(), None);
    assert_eq!(token(data.path(), "srv", &format!("{base}/mcp")).await.unwrap().as_deref(), Some("fresh"), "the refresh token was kept and tried again");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}
#[tokio::test]
async fn a_public_grant_refuses_loopback_before_refreshing() {
    let profile = tempfile::tempdir().unwrap();
    let path = token_path(profile.path(), "srv");
    save(&path, &json!({
        "refresh_token": "fixture",
        "expires_at": 0,
        "token_endpoint": "http://127.0.0.1:1/token",
        "resource": "https://mcp.example/mcp"
    })).unwrap();
    let error = authorization(profile.path(), profile.path(), "srv", "https://mcp.example/mcp").await.err().expect("public grant must be refused");
    assert!(error.to_string().contains("cannot refresh through loopback"), "{error}");
}

#[tokio::test]
async fn two_chats_share_a_rotated_refresh_token() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let endpoint = Router::new().route("/token", post({
        let calls = calls.clone();
        move || {
            let issued = calls.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                Json(if issued { json!({"access_token":"fresh","refresh_token":"rotated","expires_in":3600}) }
                     else { json!({"error":"invalid_grant"}) })
            }
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
    let data = tempfile::tempdir().unwrap();
    save(&token_path(data.path(), "fixture"), &json!({"refresh_token":"old","expires_at":0,"token_endpoint":url,"client_id":"fixture","resource":url})).unwrap();
    let (first, second) = tokio::join!(token(data.path(), "fixture", &url), token(data.path(), "fixture", &url));
    assert_eq!(first.unwrap().as_deref(), Some("fresh"));
    assert_eq!(second.unwrap().as_deref(), Some("fresh"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}

/// Loopback stub provider: discovery metadata, dynamic registration
/// (issuing a client secret), and a token endpoint that records the
/// exchange form so tests can pin what was sent without any network.
async fn oauth_stub_provider() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    oauth_stub_provider_with_secret(true).await
}

async fn oauth_stub_provider_with_secret(
    with_secret: bool,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let exchanges = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = exchanges.clone();
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(move |body: String| async move {
            assert!(body.contains("127.0.0.1:40123"), "registration must carry the client redirect");
            if with_secret {
                Json(json!({"client_id":"c-1","client_secret":"reg-secret"}))
            } else {
                Json(json!({"client_id":"c-1"}))
            }
        }))
        .route("/token", post(move |body: String| {
            let recorded = recorded.clone();
            async move {
                recorded.lock().unwrap().push(body);
                Json(json!({"access_token":"oauth-access","refresh_token":"r-1","expires_in":3600}))
            }
        }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    (base, exchanges)
}

fn oauth_state(auth_url: &str) -> String {
    Url::parse(auth_url).unwrap().query_pairs()
        .find(|(name, _)| name == "state").unwrap().1.into_owned()
}

fn oauth_named_server(root: &Path, url: &str) {
    crate::connector::add_server(root, "files", url, std::collections::BTreeMap::new(), None, true).unwrap();
}

#[test]
fn reservations_count_towards_the_pending_limit_until_they_expire() {
    let data = tempfile::tempdir().unwrap();
    let url = "https://mcp.example/mcp";
    oauth_named_server(data.path(), url);
    let entry = crate::connector::server(data.path(), "files").unwrap().unwrap();
    let snapshot = crate::mcp_store::CredentialSnapshot::of(&entry);
    let flows = Flows::default();
    let reserve = |name: &str, now| flows.reserve(name, url.into(), snapshot.clone(), false, now);
    for n in 0..MAX_PENDING_FLOWS {
        reserve(&format!("server-{n}"), 0).unwrap();
    }
    // Diagnostics identify the store without exposing pending authorization data.
    assert_eq!(format!("{flows:?}"), "Flows { .. }");
    assert!(matches!(reserve("server-0", 0), Err(FlowError::InProgress(_))));
    assert!(matches!(reserve("extra", FLOW_TTL_SECONDS - 1), Err(FlowError::TooMany)));
    reserve("extra", FLOW_TTL_SECONDS).unwrap();
    assert_eq!(flows.lock().len(), 1);
    flows.purge(2 * FLOW_TTL_SECONDS - 1);
    assert_eq!(flows.lock().len(), 1);
    flows.purge(2 * FLOW_TTL_SECONDS);
    assert!(flows.lock().is_empty());
}

#[tokio::test]
async fn oauth_named_flow_persists_the_access_token_sealed_in_the_store() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, exchanges) = oauth_stub_provider().await;
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let started = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap();
    assert!(!started.session_id.is_empty());
    assert!(started.expires_at > now(), "start reports an expiry");
    assert!(!started.auth_url.contains("reg-secret"), "no client secret in the auth URL");
    assert!(!started.auth_url.contains("oauth-access"), "no token in the auth URL");
    // One pending flow per server at a time.
    let again = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap_err();
    assert!(matches!(again, FlowError::InProgress(_)), "{again:?}");

    let state = oauth_state(&started.auth_url);
    let pending = flows.poll(&started.session_id, "files");
    assert_eq!(pending.status, "pending");
    assert_eq!(pending.auth_url.as_deref(), Some(started.auth_url.as_str()));

    // A wrong state is refused without consuming the flow.
    let wrong = flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some("wrong-state"), None, None)
        .await
        .unwrap_err();
    assert!(matches!(wrong, FlowError::StateMismatch), "{wrong:?}");
    assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
    assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());

    flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, Some(&base))
        .await
        .unwrap();
    let approved = flows.poll(&started.session_id, "files");
    assert_eq!(approved.status, "approved");
    assert_eq!(approved.auth_url, None, "terminal flows omit the auth URL");
    let rendered = format!("{approved:?}{started:?}");
    assert!(!rendered.contains("oauth-access") && !rendered.contains("reg-secret"), "flow views never echo secrets");

    let stored = crate::connector::server(data.path(), "files").unwrap().unwrap();
    assert!(stored.has_token());
    assert_eq!(stored.auth(), "bearer");
    assert!(crate::secret::unseal(stored.token.as_deref().unwrap()).unwrap() == "oauth-access", "stored fixture credential did not match");
    let text = std::fs::read_to_string(data.path().join(crate::mcp_store::STORE_FILE)).unwrap();
    assert!(!text.contains("oauth-access") && !text.contains("reg-secret"), "store text mismatch");

    let bodies = exchanges.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    for fragment in ["grant_type=authorization_code", "code=code-1", "code_verifier=", "client_secret=reg-secret", "token_endpoint_auth_method=client_secret_post", "redirect_uri=http%3A%2F%2F127.0.0.1%3A40123%2Fcallback"] {
        assert!(bodies[0].contains(fragment), "exchange form missing {fragment}: {}", bodies[0]);
    }

    // The callback is single-use: a replay is refused.
    let replay = flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
        .await
        .unwrap_err();
    assert!(matches!(replay, FlowError::AlreadyReceived), "{replay:?}");
}

#[tokio::test]
async fn oauth_named_flows_expire_and_cancelled_flows_refuse_callbacks() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, _exchanges) = oauth_stub_provider().await;
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let redirect = Some("http://127.0.0.1:40123/callback");

    // Time spent waiting on discovery must not consume the sign-in window.
    let start = flows.start_at(data.path(), "files", redirect, false, 1_000);
    tokio::pin!(start);
    assert!(futures_util::poll!(&mut start).is_pending());
    tokio::time::sleep(Duration::from_secs(1)).await;
    let started = start.await.unwrap();
    assert!(started.expires_at >= 1_001 + FLOW_TTL_SECONDS);
    let state = oauth_state(&started.auth_url);
    let expired = flows
        .callback_at(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None, started.expires_at + 1)
        .await
        .unwrap_err();
    assert!(matches!(expired, FlowError::Expired), "{expired:?}");
    let snapshot = flows.poll_at(&started.session_id, "files", started.expires_at + 1);
    assert_eq!(snapshot.status, "error");
    assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("expired")), "{snapshot:?}");
    assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());

    let started = flows.start_at(data.path(), "files", redirect, false, 5_000).await.unwrap();
    let state = oauth_state(&started.auth_url);
    let cancelled = flows.cancel_at(&started.session_id, "files", 5_001);
    assert!(cancelled.ok && cancelled.status == Some("error"), "{cancelled:?}");
    assert!(!flows.fail_if_exchanging(&started.session_id, "late failure".into()));
    let snapshot = flows.poll_at(&started.session_id, "files", 5_002);
    assert_eq!(snapshot.status, "error");
    assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("cancelled")), "{snapshot:?}");
    let refused = flows
        .callback_at(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None, 5_003)
        .await
        .unwrap_err();
    assert!(matches!(refused, FlowError::Ended), "{refused:?}");
    // Cancelling a finished flow is idempotent; no token was persisted.
    assert!(flows.cancel_at(&started.session_id, "files", 5_004).ok);
    assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
    // A flow bound to one server name does not poll under another.
    let mismatch = flows.poll_at(&started.session_id, "other", 5_004);
    assert_eq!(mismatch.status, "error");
    assert!(mismatch.error_message.as_deref().is_some_and(|m| m.contains("mismatch")), "{mismatch:?}");
}

#[tokio::test]
async fn oauth_named_flow_refuses_unknown_servers_and_non_loopback_redirects() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, _exchanges) = oauth_stub_provider().await;
    let flows = Flows::default();
    let ghost = flows
        .start(data.path(), "ghost", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap_err();
    assert!(matches!(ghost, FlowError::ServerNotFound(_)), "{ghost:?}");

    oauth_named_server(data.path(), &format!("{base}/mcp"));
    for redirect in [
        None,
        Some("https://127.0.0.1:40123/callback"),
        Some("http://127.0.0.1/callback"),
        Some("http://user@127.0.0.1:40123/callback"),
        Some("http://example.com:40123/callback"),
    ] {
        let refused = flows.start(data.path(), "files", redirect, false).await.unwrap_err();
        assert!(matches!(refused, FlowError::InvalidRedirect(_)), "{redirect:?}: {refused:?}");
    }
    // Unknown sessions poll as the stock error status, never pending.
    let unknown = flows.poll("no-such-session", "files");
    assert_eq!(unknown.status, "error");
    assert!(unknown.error_message.as_deref().is_some_and(|m| m.contains("not found or expired")), "{unknown:?}");
}

#[tokio::test]
async fn oauth_cancel_during_exchange_does_not_persist_or_authorize() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    // Token endpoint gated on a Notify so the cancel lands mid-exchange.
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1","client_secret":"reg-secret"})) }))
        .route("/token", post({
            let entered = entered.clone();
            let release = release.clone();
            move |_body: String| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({"access_token":"oauth-access","expires_in":3600}))
                }
            }
        }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = std::sync::Arc::new(Flows::default());
    let started = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap();
    let state = oauth_state(&started.auth_url);
    let root = data.path().to_owned();
    let session_id = started.session_id.clone();
    let exchanging = {
        let flows = flows.clone();
        tokio::spawn(async move {
            flows
                .callback(&root, &session_id, "files", Some("code-1"), Some(&state), None, None)
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("token endpoint entered");
    // Poll during exchanging still reports pending (wire-compatible).
    assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
    let cancelled = flows.cancel(&started.session_id, "files");
    assert!(cancelled.ok && cancelled.status == Some("error"), "{cancelled:?}");
    release.notify_one();
    let result = exchanging.await.unwrap();
    assert!(matches!(result, Err(FlowError::Ended)), "{result:?}");
    assert!(
        !crate::connector::server(data.path(), "files").unwrap().unwrap().has_token(),
        "a token exchanged after cancel must not persist"
    );
    let snapshot = flows.poll(&started.session_id, "files");
    assert_eq!(snapshot.status, "error", "{snapshot:?}");
    assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("cancelled")), "{snapshot:?}");
    assert_eq!(snapshot.auth_url, None);
}

#[tokio::test]
async fn oauth_server_url_change_mid_flow_refuses_persist() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, _exchanges) = oauth_stub_provider().await;
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let started = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap();
    let state = oauth_state(&started.auth_url);
    // Substitute the server URL under the same name before the callback.
    assert!(crate::connector::remove_server(data.path(), "files").unwrap());
    crate::connector::add_server(
        data.path(),
        "files",
        "http://127.0.0.1:9/mcp",
        std::collections::BTreeMap::new(),
        None,
        true,
    )
    .unwrap();
    let refused = flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
        .await
        .unwrap_err();
    assert!(matches!(refused, FlowError::ServerChanged), "{refused:?}");
    let stored = crate::connector::server(data.path(), "files").unwrap().unwrap();
    assert_eq!(stored.url, "http://127.0.0.1:9/mcp");
    assert!(!stored.has_token(), "no token may land on the substituted entry");
    let snapshot = flows.poll(&started.session_id, "files");
    assert_eq!(snapshot.status, "error", "{snapshot:?}");
    assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("changed")), "{snapshot:?}");
}

#[test]
fn oauth_discovery_metadata_steering_is_refused_for_public_servers() {
    let configured = Url::parse("https://mcp.example.com/mcp").unwrap();
    let issuer = Url::parse("https://auth.example.com").unwrap();
    for bad in [
        "http://127.0.0.1:9999/token",
        "https://127.0.0.1/token",
        "http://localhost:9999/token",
        "https://10.0.0.5/token",
        "https://192.168.1.5/token",
        "https://169.254.169.254/latest/token",
        "https://[fd00::1]/token",
        "https://[fe80::1]/token",
        "https://[::ffff:127.0.0.1]/token",
        "https://[::ffff:10.0.0.1]/token",
        "https://[::ffff:169.254.169.254]/token",
        "https://[2001:db8::1]/token",
        "http://auth.example.com/token",
        "https://user@auth.example.com/token",
    ] {
        let meta = json!({
            "authorization_endpoint": "https://auth.example.com/authorize",
            "token_endpoint": bad,
            "registration_endpoint": "https://auth.example.com/register",
        });
        assert!(
            validate_metadata_endpoints(&meta, &issuer, &configured).is_err(),
            "token endpoint {bad} must be refused for a public configured server"
        );
    }
    // A loopback steering attempt on the registration endpoint too.
    let meta = json!({
        "token_endpoint": "https://auth.example.com/token",
        "registration_endpoint": "http://127.0.0.1:9999/register",
    });
    assert!(validate_metadata_endpoints(&meta, &issuer, &configured).is_err());
    // Same-origin issuer endpoints and public HTTPS elsewhere are fine.
    for good in ["https://auth.example.com/token", "https://other.example.net/token"] {
        let meta = json!({"token_endpoint": good});
        assert!(
            validate_metadata_endpoints(&meta, &issuer, &configured).is_ok(),
            "token endpoint {good} must be accepted"
        );
    }
    // The issuer itself may not be steered to loopback or plaintext.
    assert!(!issuer_allowed(&Url::parse("http://127.0.0.1:9999").unwrap(), &configured));
    assert!(!issuer_allowed(&Url::parse("https://127.0.0.1").unwrap(), &configured));
    assert!(issuer_allowed(&Url::parse("https://auth.example.com").unwrap(), &configured));
    // A loopback-configured server keeps working with loopback stubs.
    let local = Url::parse("http://127.0.0.1:1234/mcp").unwrap();
    let local_issuer = Url::parse("http://127.0.0.1:1234").unwrap();
    for good in ["http://127.0.0.1:1234/token", "http://127.0.0.1:9999/token"] {
        let meta = json!({"token_endpoint": good});
        assert!(
            validate_metadata_endpoints(&meta, &local_issuer, &local).is_ok(),
            "loopback stub endpoint {good} must be accepted for a loopback server"
        );
    }
    let meta = json!({"token_endpoint": "http://example.com/token"});
    assert!(validate_metadata_endpoints(&meta, &local_issuer, &local).is_err());
}

#[tokio::test]
async fn oauth_discovery_deadline_is_enforced_between_candidates() {
    let http = client().unwrap();
    let server = Url::parse("https://mcp.example.com/mcp").unwrap();
    let deadline = std::time::Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(std::time::Instant::now);
    let error = discover_until(&http, &server, deadline).await.unwrap_err();
    assert!(error.to_string().contains("timed out"), "{error}");
}

#[tokio::test]
async fn oauth_concurrent_starts_reserve_exactly_one_flow() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    // Discovery gated so the first start is still in flight (its
    // Starting placeholder reserved) when the second start arrives.
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({
            let i = base.clone();
            let entered = entered.clone();
            let release = release.clone();
            move || {
                let i = i.clone();
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({"authorization_servers":[i]}))
                }
            }
        }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = std::sync::Arc::new(Flows::default());
    let first = {
        let flows = flows.clone();
        let root = data.path().to_owned();
        tokio::spawn(async move {
            flows.start(&root, "files", Some("http://127.0.0.1:40123/callback"), false).await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("discovery entered");
    let second = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap_err();
    assert!(matches!(second, FlowError::InProgress(_)), "{second:?}");
    assert_eq!(flows.lock().len(), 1, "exactly one reserved flow");
    release.notify_one();
    let started = first.await.unwrap().unwrap();
    assert_eq!(flows.lock().len(), 1);
    assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
}

#[test]
fn oauth_terminal_flows_are_retained_by_count_not_expiry() {
    fn flow(status: FlowStatus, expires_at: i64, seq: u64) -> PendingFlow {
        PendingFlow {
            server_name: "files".to_owned(),
            resource: String::new(),
            client_id: String::new(),
            client_secret: None,
            token_endpoint: String::new(),
            redirect_uri: String::new(),
            verifier: String::new(),
            expected_state: String::new(),
            auth_url: "http://127.0.0.1/authorize".to_owned(),
            issuer: String::new(),
            credential_snapshot: crate::mcp_store::CredentialSnapshot {
                entry_binding: String::new(),
                url: String::new(),
                token: None,
                env_token: false,
                enabled: true,
                authorization_header: None,
            },
            replace: false,
            expires_at,
            status,
            error: None,
            consumed: true,
            attempts: 0,
            seq,
        }
    }
    let flows = Flows::default();
    {
        let mut held = flows.lock();
        for i in 0..20 {
            held.insert(format!("s{i}"), flow(FlowStatus::Authorized, 100, i));
        }
    }
    // Long past their pending expiry, the most recent terminal flows
    // still poll as approved instead of flipping to not-found.
    flows.purge(10_000);
    assert_eq!(flows.lock().len(), MAX_TERMINAL_FLOWS);
    let newest = flows.poll_at("s19", "files", 10_000);
    assert_eq!(newest.status, "approved", "{newest:?}");
    assert_eq!(newest.auth_url, None);
    let evicted = flows.poll_at("s0", "files", 10_000);
    assert_eq!(evicted.status, "error");
    assert!(
        evicted.error_message.as_deref().is_some_and(|m| m.contains("not found or expired")),
        "{evicted:?}"
    );
    // Expired pending flows are still purged outright.
    flows.lock().insert("pending-old".to_owned(), flow(FlowStatus::Pending, 100, 99));
    flows.purge(10_000);
    assert_eq!(flows.poll_at("pending-old", "files", 10_000).status, "error");
    assert_eq!(flows.lock().len(), MAX_TERMINAL_FLOWS);
}

#[tokio::test]
async fn oauth_start_refuses_credential_clobber_unless_replace() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, _exchanges) = oauth_stub_provider().await;
    let root = data.path();
    crate::connector::add_server(root, "stored", &format!("{base}/mcp"), std::collections::BTreeMap::new(), Some("existing-secret-value"), true).unwrap();
    crate::connector::add_server(root, "envsrc", &format!("{base}/mcp"), std::collections::BTreeMap::new(), None, true).unwrap();
    crate::mcp_store::mutate(root, || crate::connector::servers(root), |servers| {
        let entry = servers.iter_mut().find(|server| server.name == "envsrc").unwrap();
        entry.env_token = true;
        entry.token = None;
        Ok(())
    })
    .unwrap();
    crate::connector::add_server(root, "disabled", &format!("{base}/mcp"), std::collections::BTreeMap::new(), None, false).unwrap();
    let flows = Flows::default();
    let redirect = Some("http://127.0.0.1:40123/callback");
    for name in ["stored", "envsrc", "disabled"] {
        let refused = flows.start(root, name, redirect, false).await.unwrap_err();
        assert!(matches!(refused, FlowError::CredentialClobber), "{name}: {refused:?}");
        assert_eq!(
            refused.to_string(),
            "MCP server already has a credential or is disabled; pass replace=true to re-authorize",
            "{name}: static refusal message"
        );
        assert!(!refused.to_string().contains("existing-secret-value"), "{name}");
    }
    assert_eq!(flows.lock().len(), 0, "refused starts reserve no flow");
    // Explicit replace proceeds and completes the round trip.
    let started = flows.start(root, "stored", redirect, true).await.unwrap();
    let state = oauth_state(&started.auth_url);
    flows
        .callback(root, &started.session_id, "stored", Some("code-1"), Some(&state), None, None)
        .await
        .unwrap();
    let stored = crate::connector::server(root, "stored").unwrap().unwrap();
    assert!(crate::secret::unseal(stored.token.as_deref().unwrap()).unwrap() == "oauth-access", "stored fixture credential did not match");
    for name in ["envsrc", "disabled"] {
        let started = flows.start(root, name, redirect, true).await.unwrap();
        assert_eq!(flows.poll(&started.session_id, name).status, "pending");
        assert!(flows.cancel(&started.session_id, name).ok);
    }
}

#[tokio::test]
async fn oauth_callback_iss_mismatch_refuses_without_consuming() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, _exchanges) = oauth_stub_provider().await;
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let started = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap();
    let state = oauth_state(&started.auth_url);
    let refused = flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, Some("https://evil.example.com"))
        .await
        .unwrap_err();
    assert!(matches!(refused, FlowError::IssMismatch), "{refused:?}");
    assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
    assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
    // Same origin but a different path is a different issuer: exact
    // `iss` binding refuses it without consuming the flow.
    let wrong_path = flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, Some(&format!("{base}/some/path")))
        .await
        .unwrap_err();
    assert!(matches!(wrong_path, FlowError::IssMismatch), "{wrong_path:?}");
    assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
    // The exact discovered issuer (trailing slash normalized away)
    // completes the flow.
    flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, Some(&format!("{base}/")))
        .await
        .unwrap();
    assert_eq!(flows.poll(&started.session_id, "files").status, "approved");
}

#[tokio::test]
async fn oauth_wrong_state_attempt_budget_fails_the_flow() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, _exchanges) = oauth_stub_provider().await;
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let started = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap();
    let state = oauth_state(&started.auth_url);
    for attempt in 1..=MAX_CALLBACK_ATTEMPTS {
        let refused = flows
            .callback(data.path(), &started.session_id, "files", Some("code-1"), Some("wrong-state"), None, None)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::StateMismatch), "attempt {attempt}: {refused:?}");
        if attempt < MAX_CALLBACK_ATTEMPTS {
            assert_eq!(flows.poll(&started.session_id, "files").status, "pending", "attempt {attempt}");
        }
    }
    let snapshot = flows.poll(&started.session_id, "files");
    assert_eq!(snapshot.status, "error", "{snapshot:?}");
    assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("state mismatch")), "{snapshot:?}");
    assert_eq!(snapshot.auth_url, None);
    let late = flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
        .await
        .unwrap_err();
    assert!(matches!(late, FlowError::Ended), "{late:?}");
    assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
}

#[tokio::test]
async fn oauth_provider_error_consumes_and_fails_the_flow() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, _exchanges) = oauth_stub_provider().await;
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let redirect = Some("http://127.0.0.1:40123/callback");

    let started = flows.start(data.path(), "files", redirect, false).await.unwrap();
    let state = oauth_state(&started.auth_url);
    // A provider error carrying a wrong state does not consume the flow.
    let refused = flows
        .callback(data.path(), &started.session_id, "files", None, Some("wrong-state"), Some("access_denied"), None)
        .await
        .unwrap_err();
    assert!(matches!(refused, FlowError::StateMismatch), "{refused:?}");
    assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
    // With the matching state it consumes and fails the flow.
    let failed = flows
        .callback(data.path(), &started.session_id, "files", None, Some(&state), Some("access_denied"), None)
        .await
        .unwrap_err();
    assert!(matches!(failed, FlowError::ProviderError(_)), "{failed:?}");
    let snapshot = flows.poll(&started.session_id, "files");
    assert_eq!(snapshot.status, "error", "{snapshot:?}");
    assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("access_denied")), "{snapshot:?}");
    assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());

    // And with no state supplied at all.
    let started = flows.start(data.path(), "files", redirect, false).await.unwrap();
    let failed = flows
        .callback(data.path(), &started.session_id, "files", None, None, Some("access_denied"), None)
        .await
        .unwrap_err();
    assert!(matches!(failed, FlowError::ProviderError(_)), "{failed:?}");
    assert_eq!(flows.poll(&started.session_id, "files").status, "error");
    assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
}

#[tokio::test]
async fn oauth_token_request_sends_no_secret_when_none_registered() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, exchanges) = oauth_stub_provider_with_secret(false).await;
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let started = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap();
    let state = oauth_state(&started.auth_url);
    flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
        .await
        .unwrap();
    let bodies = exchanges.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(bodies[0].contains("grant_type=authorization_code"), "{}", bodies[0]);
    assert!(!bodies[0].contains("client_secret"), "no secret may be sent: {}", bodies[0]);
    assert!(!bodies[0].contains("token_endpoint_auth_method"), "{}", bodies[0]);
}

#[tokio::test]
async fn oauth_token_the_store_would_refuse_fails_at_finalize() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    // The token endpoint issues a credential normalization rejects:
    // finalize must fail the flow, never authorize or persist it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }))
        .route("/token", post(|| async { Json(json!({"access_token":"Bearer","expires_in":3600})) }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let started = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap();
    let state = oauth_state(&started.auth_url);
    let refused = flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
        .await
        .unwrap_err();
    assert!(matches!(refused, FlowError::PersistFailed), "{refused:?}");
    let snapshot = flows.poll(&started.session_id, "files");
    assert_eq!(snapshot.status, "error", "{snapshot:?}");
    assert!(
        snapshot.error_message.as_deref().is_some_and(|m| m.contains("could not be saved")),
        "{snapshot:?}"
    );
    assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
}

#[tokio::test]
async fn oauth_header_only_credential_is_refused_without_replace_and_never_clobbered() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, _exchanges) = oauth_stub_provider().await;
    let root = data.path();
    // Authorization-header-only credentials: a Basic header and a
    // Bearer template. Neither has a stored/env token, yet both
    // present a credential (`auth() == "bearer"`) the persist step
    // would strip, so start must refuse without `replace`.
    for (name, header) in [
        ("basic", "Basic basic-secret"),
        ("template", "Bearer ${MERCURY_TEST_TOKEN}"),
    ] {
        let headers = std::collections::BTreeMap::from([( "authorization".to_owned(), header.to_owned())]);
        crate::connector::add_server(root, name, &format!("{base}/mcp"), headers, None, true).unwrap();
        let stored = crate::connector::server(root, name).unwrap().unwrap();
        assert!(!stored.has_token() && !stored.env_token, "{name} has no token credential");
        assert_eq!(stored.auth(), "bearer", "{name} presents a header credential");
        let flows = Flows::default();
        let refused = flows
            .start(root, name, Some("http://127.0.0.1:40123/callback"), false)
            .await
            .unwrap_err();
        assert!(matches!(refused, FlowError::CredentialClobber), "{name}: {refused:?}");
        assert_eq!(flows.lock().len(), 0, "{name}: refused starts reserve no flow");
        // The header survived the refused start untouched.
        let after = crate::connector::server(root, name).unwrap().unwrap();
        assert_eq!(
            crate::secret::unseal(&after.headers["authorization"]).unwrap(),
            header,
            "{name}"
        );
    }
}

#[tokio::test]
async fn oauth_credential_installed_mid_flow_is_not_clobbered_by_callback() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, _exchanges) = oauth_stub_provider().await;
    let root = data.path();
    oauth_named_server(root, &format!("{base}/mcp"));
    crate::connector::add_server(root, "header2", &format!("{base}/mcp"), std::collections::BTreeMap::new(), None, true).unwrap();
    let flows = Flows::default();
    let redirect = Some("http://127.0.0.1:40123/callback");

    // A token installed at the same URL after start survives the
    // callback: the snapshot CAS refuses the stale persist.
    let started = flows.start(root, "files", redirect, false).await.unwrap();
    let state = oauth_state(&started.auth_url);
    crate::connector::set_server_api_key(root, "files", "installed-mid-flow").unwrap();
    let refused = flows
        .callback(root, &started.session_id, "files", Some("code-1"), Some(&state), None, None)
        .await
        .unwrap_err();
    assert!(matches!(refused, FlowError::ServerChanged), "{refused:?}");
    let stored = crate::connector::server(root, "files").unwrap().unwrap();
    assert_eq!(
        crate::secret::unseal(stored.token.as_deref().unwrap()).unwrap(),
        "installed-mid-flow",
        "the mid-flow credential must not be clobbered"
    );
    assert_eq!(flows.poll(&started.session_id, "files").status, "error");

    // Same for an Authorization header installed mid-flow.
    let started = flows.start(root, "header2", redirect, false).await.unwrap();
    let state = oauth_state(&started.auth_url);
    crate::mcp_store::mutate(root, || crate::connector::servers(root), |servers| {
        let entry = servers.iter_mut().find(|server| server.name == "header2").unwrap();
        entry.headers.insert("authorization".to_owned(), "Basic mid-flow-secret".to_owned());
        Ok(())
    })
    .unwrap();
    let refused = flows
        .callback(root, &started.session_id, "header2", Some("code-1"), Some(&state), None, None)
        .await
        .unwrap_err();
    assert!(matches!(refused, FlowError::ServerChanged), "{refused:?}");
    let stored = crate::connector::server(root, "header2").unwrap().unwrap();
    assert!(!stored.has_token(), "no OAuth token may replace the mid-flow header");
    assert_eq!(
        crate::secret::unseal(&stored.headers["authorization"]).unwrap(),
        "Basic mid-flow-secret",
        "the mid-flow header must not be stripped by the stale persist"
    );
}

#[test]
fn oauth_loopback_classification_is_unified() {
    // `https()` (point-of-use scheme gate) and the client redirect
    // validation share the one loopback definition.
    for url in [
        "http://127.0.0.1:9999/token",
        "http://[::1]:9999/token",
        "http://localhost:9999/token",
        "http://app.localhost:9999/token",
        "http://[::ffff:127.0.0.1]:9999/token",
    ] {
        assert!(https(url).is_ok(), "{url} must be accepted as loopback");
    }
    for url in ["ftp://127.0.0.1/token", "http://[::ffff:10.0.0.1]/token"] {
        assert!(https(url).is_err(), "{url} must be refused");
    }
    assert_eq!(
        validated_client_redirect("http://[::1]:40123/callback").unwrap(),
        "http://[::1]:40123/callback"
    );
    assert!(validated_client_redirect("http://[::ffff:10.0.0.1]:40123/callback").is_err());
}

#[tokio::test]
async fn oauth_dns_steering_to_non_public_addresses_is_refused() {
    use std::net::IpAddr;
    let configured = Url::parse("https://mcp.example.com/mcp").unwrap();
    let targets = vec![Url::parse("https://sneaky.example.com/token").unwrap()];
    let loopback: Vec<IpAddr> = vec![IpAddr::from([127, 0, 0, 1])];
    let refused = validate_dns_targets(&targets, &configured, |_host: String, _port: u16| {
        let loopback = loopback.clone();
        async move { Ok(loopback) }
    })
    .await;
    assert!(refused.is_err(), "a hostname resolving to 127.0.0.1 must be refused");
    let mapped: Vec<IpAddr> =
        vec!["::ffff:127.0.0.1".parse().unwrap(), IpAddr::from([8, 8, 8, 8])];
    let refused = validate_dns_targets(&targets, &configured, |_host: String, _port: u16| {
        let mapped = mapped.clone();
        async move { Ok(mapped) }
    })
    .await;
    assert!(refused.is_err(), "any non-public address in the set refuses the host");
    let public: Vec<IpAddr> = vec![
        IpAddr::from([93, 184, 216, 34]),
        "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap(),
    ];
    validate_dns_targets(&targets, &configured, |_host: String, _port: u16| {
        let public = public.clone();
        async move { Ok(public) }
    })
    .await
    .unwrap();
    // Mapped/ULA/link-local literals classify non-public directly.
    for literal in [
        "https://[::ffff:127.0.0.1]/token",
        "https://[::ffff:10.0.0.1]/token",
        "https://[fd00::1]/token",
        "https://[fe80::1]/token",
        "https://[2001:db8::1]/token",
    ] {
        assert!(
            host_is_non_public(&Url::parse(literal).unwrap()),
            "{literal} must be non-public"
        );
    }
    assert!(!host_is_non_public(&Url::parse("https://[::ffff:8.8.8.8]/token").unwrap()));
    // A loopback-configured server keeps its allowance: the resolver
    // is never consulted.
    let local = Url::parse("http://127.0.0.1:1234/mcp").unwrap();
    let loopback_target = [Url::parse("http://localhost:9999/token").unwrap()];
    validate_dns_targets(&loopback_target, &local, |_host: String, _port: u16| async move {
        std::result::Result::<Vec<IpAddr>, anyhow::Error>::Err(anyhow::anyhow!("must not be called"))
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oauth_cancel_during_atomic_persist_cannot_split_token_and_status() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let (base, exchanges) = oauth_stub_provider().await;
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = std::sync::Arc::new(Flows::default());
    let started = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap();
    let state = oauth_state(&started.auth_url);
    // Hold the store lock so the callback's persist blocks inside
    // the CAS while holding the Flows lock.
    let store_lock = crate::mcp_store::lock_store(data.path()).unwrap();
    let root = data.path().to_owned();
    let session_id = started.session_id.clone();
    let exchanging = {
        let flows = flows.clone();
        let state = state.clone();
        tokio::spawn(async move {
            flows
                .callback(&root, &session_id, "files", Some("code-1"), Some(&state), None, None)
                .await
        })
    };
    // Wait until the token endpoint answered, then let the callback
    // reach the blocked persist.
    for _ in 0..200 {
        if exchanges.lock().unwrap().len() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel_flows = flows.clone();
    let cancel_session = started.session_id.clone();
    std::thread::spawn(move || {
        let outcome = cancel_flows.cancel(&cancel_session, "files");
        let _ = tx.send((outcome.ok, outcome.status.map(str::to_owned)));
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        rx.try_recv().is_err(),
        "cancel must block on the atomic persist instead of racing it"
    );
    drop(store_lock);
    let result = exchanging.await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    let (ok, status) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(ok && status.as_deref() == Some("approved"), "cancel observes the authorized flow");
    let stored = crate::connector::server(data.path(), "files").unwrap().unwrap();
    assert_eq!(
        crate::secret::unseal(stored.token.as_deref().unwrap()).unwrap(),
        "oauth-access",
        "token stored and poll approved must agree"
    );
    assert_eq!(flows.poll(&started.session_id, "files").status, "approved");
}

#[tokio::test]
async fn oauth_exchange_crossing_expiry_finalizes_expired_without_persisting() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }))
        .route("/token", post({
            let entered = entered.clone();
            let release = release.clone();
            move |_body: String| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({"access_token":"oauth-access","expires_in":3600}))
                }
            }
        }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = std::sync::Arc::new(Flows::default());
    // Flow expires at 1000 + TTL; the callback enters at 1899 and
    // the gated exchange runs past the boundary.
    let started = flows.start_at(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false, 1_000).await.unwrap();
    let state = oauth_state(&started.auth_url);
    let root = data.path().to_owned();
    let session_id = started.session_id.clone();
    let exchanging = {
        let flows = flows.clone();
        tokio::spawn(async move {
            flows
                .callback_at(&root, &session_id, "files", Some("code-1"), Some(&state), None, None, 1_000 + FLOW_TTL_SECONDS - 1)
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("token endpoint entered");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    release.notify_one();
    let result = exchanging.await.unwrap();
    assert!(matches!(result, Err(FlowError::Expired)), "{result:?}");
    assert!(
        !crate::connector::server(data.path(), "files").unwrap().unwrap().has_token(),
        "an exchange finalized after expiry must not persist"
    );
    let snapshot = flows.poll_at(&started.session_id, "files", 1_000 + FLOW_TTL_SECONDS + 5);
    assert_eq!(snapshot.status, "error", "{snapshot:?}");
    assert!(snapshot.error_message.as_deref().is_some_and(|m| m.contains("expired")), "{snapshot:?}");
}

#[tokio::test]
async fn oauth_oversized_bodies_are_refused_without_unbounded_reads() {
    // The capped reader itself: a declared-oversized body is
    // refused up front.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let huge = "x".repeat(MAX_OAUTH_JSON_BYTES + 1);
    let small_huge = huge.clone();
    let app = Router::new()
        .route("/huge", get(move || { let h = small_huge.clone(); async move { h } }))
        .route("/small", get(|| async { Json(json!({"ok": true})) }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let http = client().unwrap();
    let response = http.get(format!("{base}/huge")).send().await.unwrap();
    let error = json_capped(response).await.unwrap_err();
    assert!(error.to_string().contains("too large"), "{error}");
    let response = http.get(format!("{base}/small")).send().await.unwrap();
    assert_eq!(json_capped(response).await.unwrap()["ok"], true);

    // End to end: an oversized token body fails the exchange and
    // persists nothing.
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base2 = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let huge2 = "x".repeat(MAX_OAUTH_JSON_BYTES + 1);
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base2.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base2.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }))
        .route("/token", post(move || { let h = huge2.clone(); async move { h } }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    oauth_named_server(data.path(), &format!("{base2}/mcp"));
    let flows = Flows::default();
    let started = flows.start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false).await.unwrap();
    let state = oauth_state(&started.auth_url);
    let refused = flows
        .callback(data.path(), &started.session_id, "files", Some("code-1"), Some(&state), None, None)
        .await
        .unwrap_err();
    assert!(matches!(refused, FlowError::ExchangeFailed), "{refused:?}");
    assert!(!crate::connector::server(data.path(), "files").unwrap().unwrap().has_token());
}

#[tokio::test]
async fn oauth_oversized_discovery_body_is_refused() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let huge = "x".repeat(MAX_OAUTH_JSON_BYTES + 1);
    let app = Router::new().route(
        "/.well-known/oauth-protected-resource/mcp",
        get(move || { let h = huge.clone(); async move { h } }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let refused = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap_err();
    assert!(matches!(refused, FlowError::Discovery(_)), "{refused:?}");
    assert_eq!(flows.lock().len(), 0, "a refused start reserves no flow");
}

#[tokio::test]
async fn oauth_metadata_issuer_mismatch_is_refused() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move {
            Json(json!({"issuer":format!("{i}/elsewhere"),"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")}))
        } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = Flows::default();
    let refused = flows
        .start(data.path(), "files", Some("http://127.0.0.1:40123/callback"), false)
        .await
        .unwrap_err();
    assert!(
        matches!(refused, FlowError::Discovery(ref message) if message.contains("issuer")),
        "{refused:?}"
    );
    assert_eq!(flows.lock().len(), 0);
}

#[tokio::test]
async fn oauth_dropped_start_releases_the_reserved_placeholder() {
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join(".sealed-in-tests"), "").unwrap();
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({
            let i = base.clone();
            let entered = entered.clone();
            let release = release.clone();
            move || {
                let i = i.clone();
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({"authorization_servers":[i]}))
                }
            }
        }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    oauth_named_server(data.path(), &format!("{base}/mcp"));
    let flows = std::sync::Arc::new(Flows::default());
    let first = {
        let flows = flows.clone();
        let root = data.path().to_owned();
        tokio::spawn(async move {
            flows.start(&root, "files", Some("http://127.0.0.1:40123/callback"), false).await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("discovery entered");
    assert_eq!(flows.lock().len(), 1, "the Starting placeholder is reserved");
    first.abort();
    // The dropped start future's guard removes the placeholder.
    for _ in 0..200 {
        if flows.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(flows.lock().len(), 0, "a dropped start must not leak its reservation");
    release.notify_one();
    let second = {
        let flows = flows.clone();
        let root = data.path().to_owned();
        tokio::spawn(async move {
            flows.start(&root, "files", Some("http://127.0.0.1:40123/callback"), false).await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("second discovery entered");
    release.notify_one();
    let started = second.await.unwrap().unwrap();
    assert_eq!(flows.poll(&started.session_id, "files").status, "pending");
}

#[test]
fn oauth_entry_points_purge_expired_flows_and_terminal_flows_drop_secrets() {
    fn flow(status: FlowStatus, expires_at: i64, seq: u64) -> PendingFlow {
        PendingFlow {
            server_name: "files".to_owned(),
            resource: String::new(),
            client_id: "c-1".to_owned(),
            client_secret: Some("client-secret".to_owned()),
            token_endpoint: "https://auth.example.com/token".to_owned(),
            redirect_uri: String::new(),
            verifier: "verifier-secret".to_owned(),
            expected_state: "state-secret".to_owned(),
            auth_url: "https://auth.example.com/authorize?state=state-secret".to_owned(),
            issuer: String::new(),
            credential_snapshot: crate::mcp_store::CredentialSnapshot {
                entry_binding: String::new(),
                url: String::new(),
                token: Some("sealed-token".to_owned()),
                env_token: false,
                enabled: true,
                authorization_header: Some("sealed-header".to_owned()),
            },
            replace: false,
            expires_at,
            status,
            error: None,
            consumed: false,
            attempts: 0,
            seq,
        }
    }
    let flows = Flows::default();
    {
        let mut held = flows.lock();
        held.insert("old".to_owned(), flow(FlowStatus::Pending, 100, 1));
        held.insert("live".to_owned(), flow(FlowStatus::Pending, 10_000, 2));
    }
    // Polling the live flow purges the expired bystander (entry-point
    // purge), without touching the polled flow itself.
    assert_eq!(flows.poll_at("live", "files", 5_000).status, "pending");
    assert!(!flows.lock().contains_key("old"), "expired flow purged on poll entry");
    // Cancelling drops the authorization URL and held secrets.
    let outcome = flows.cancel_at("live", "files", 5_001);
    assert!(outcome.ok);
    let held = flows.lock();
    let cancelled = held.get("live").unwrap();
    assert!(cancelled.auth_url.is_empty(), "terminal flows retain no auth URL");
    assert!(cancelled.verifier.is_empty() && cancelled.expected_state.is_empty());
    assert!(cancelled.client_secret.is_none());
    assert!(cancelled.credential_snapshot.token.is_none());
    assert!(cancelled.credential_snapshot.authorization_header.is_none());
}

mod reqwest { pub fn blocking_get(url: &str) -> std::io::Result<()> {
    use std::io::{Read, Write};
    let u = ::reqwest::Url::parse(url).unwrap();
    let mut s = std::net::TcpStream::connect((u.host_str().unwrap(), u.port().unwrap()))?;
    write!(s, "GET {}?{} HTTP/1.1\r\nHost: x\r\n\r\n", u.path(), u.query().unwrap_or(""))?;
    let mut out = String::new(); let _ = s.read_to_string(&mut out); Ok(())
} }

#[test]
fn token_lifetime_must_fit_the_clock() {
    assert!(expires_at(&json!({"expires_in":i64::MAX})).is_err());
    let start = now();
    let deadline = expires_at(&json!({})).unwrap();
    assert!((start + 3600..=now() + 3600).contains(&deadline));
}
