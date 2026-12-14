use super::*;

const SESSION_HEADER: &str = "x-hermes-session-token";
const LOCAL_TOKEN: &str = "local-owner-token-0123456789abcdef";
const DEPLOYMENT_TOKEN: &str = "deployment-token-0123456789abcdef";

fn auth(allow_remote: bool, deployment_token: Option<&str>) -> Auth {
    let root = tempfile::tempdir().unwrap();
    Auth {
        published: None,
        deployment_token: deployment_token.map(str::to_owned),
        password: None,
        allow_remote,
        cookie: "__Secure-hermes_session_at_test".into(),
        oauth: mercury::OAuth::load(root.path(), None).unwrap(),
        teams: TeamsPolicy::load(root.path(), None).unwrap(),
        sign_ins: StdMutex::new(SignIns::default()),
    }
}

fn headers(host: &str, token: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, host.parse().unwrap());
    if let Some(token) = token {
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
    }
    headers
}

fn with_origin(mut headers: HeaderMap, origin: &str) -> HeaderMap {
    headers.insert(header::ORIGIN, origin.parse().unwrap());
    headers
}

fn loopback() -> SocketAddr {
    "127.0.0.1:6969".parse().unwrap()
}
fn remote_peer() -> SocketAddr {
    "203.0.113.7:41234".parse().unwrap()
}
fn status(result: std::result::Result<Access, Response>) -> StatusCode {
    result.err().expect("request should be refused").status()
}

#[test]
fn non_loopback_peers_are_refused_unless_remote_mode_is_enabled() {
    let headers = headers("192.168.1.10:6969", Some(DEPLOYMENT_TOKEN));
    let disabled = auth(false, Some(DEPLOYMENT_TOKEN));
    assert_eq!(
        disabled
            .audience(loopback(), &headers, remote_peer())
            .unwrap_err(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status(disabled.authorize(
            LOCAL_TOKEN,
            loopback(),
            &headers,
            remote_peer()
        )),
        StatusCode::FORBIDDEN
    );
}

#[test]
fn remote_requests_without_a_token_are_refused() {
    let auth = auth(true, Some(DEPLOYMENT_TOKEN));
    assert_eq!(
        status(auth.authorize(
            LOCAL_TOKEN,
            loopback(),
            &headers("192.168.1.10:6969", None),
            remote_peer()
        )),
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn remote_requests_with_the_local_owner_token_are_refused() {
    let auth = auth(true, Some(DEPLOYMENT_TOKEN));
    assert_eq!(
        status(auth.authorize(
            LOCAL_TOKEN,
            loopback(),
            &headers("192.168.1.10:6969", Some(LOCAL_TOKEN)),
            remote_peer()
        )),
        StatusCode::UNAUTHORIZED
    );
    // Even a remote peer that copies a loopback Host and Origin is Remote.
    let spoofed = with_origin(
        headers("127.0.0.1:6969", Some(LOCAL_TOKEN)),
        "http://127.0.0.1:6969",
    );
    assert_eq!(
        auth.audience(loopback(), &spoofed, remote_peer()).unwrap(),
        Audience::Remote
    );
    assert_eq!(
        status(auth.authorize(LOCAL_TOKEN, loopback(), &spoofed, remote_peer())),
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn remote_requests_with_the_deployment_token_succeed() {
    let auth = auth(true, Some(DEPLOYMENT_TOKEN));
    let access = auth
        .authorize(
            LOCAL_TOKEN,
            loopback(),
            &headers("192.168.1.10:6969", Some(DEPLOYMENT_TOKEN)),
            remote_peer(),
        )
        .expect("deployment token authenticates a remote peer");
    assert_eq!(access.audience, Audience::Remote);
    assert_eq!(access.identity.provider, "session-token");
}

#[test]
fn deployment_token_guesses_are_throttled_and_success_clears_them() {
    let auth = auth(true, Some(DEPLOYMENT_TOKEN));
    let wrong = headers("192.168.1.10:6969", Some("guessed-token-0123456789abcdef"));
    for _ in 0..LOGIN_ATTEMPT_LIMIT {
        assert_eq!(
            status(auth.authorize(LOCAL_TOKEN, loopback(), &wrong, remote_peer())),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        status(auth.authorize(LOCAL_TOKEN, loopback(), &wrong, remote_peer())),
        StatusCode::TOO_MANY_REQUESTS
    );
    // A correct token still authenticates and clears the counter, so a
    // burst of guesses cannot lock the legitimate operator out.
    auth.authorize(
        LOCAL_TOKEN,
        loopback(),
        &headers("192.168.1.10:6969", Some(DEPLOYMENT_TOKEN)),
        remote_peer(),
    )
    .expect("deployment token authenticates after failed guesses");
    assert_eq!(
        status(auth.authorize(LOCAL_TOKEN, loopback(), &wrong, remote_peer())),
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn multi_credential_guesses_count_against_the_token_throttle() {
    let auth = auth(true, Some(DEPLOYMENT_TOKEN));
    let mut headers = headers("192.168.1.10:6969", Some("guessed-token-0123456789abcdef"));
    headers.insert(
        SESSION_HEADER,
        "dummy-second-credential".parse().unwrap(),
    );
    for _ in 0..LOGIN_ATTEMPT_LIMIT {
        assert_eq!(
            status(auth.authorize(LOCAL_TOKEN, loopback(), &headers, remote_peer())),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        status(auth.authorize(LOCAL_TOKEN, loopback(), &headers, remote_peer())),
        StatusCode::TOO_MANY_REQUESTS,
        "a dummy second credential must not make token guesses free"
    );
}

#[test]
fn local_owner_token_guesses_are_throttled_and_success_clears_them() {
    let auth = auth(false, Some(DEPLOYMENT_TOKEN));
    // A request that presents no credential is not a guess and never counts.
    for _ in 0..LOGIN_ATTEMPT_LIMIT {
        assert_eq!(
            status(auth.authorize(
                LOCAL_TOKEN,
                loopback(),
                &headers("127.0.0.1:6969", None),
                loopback()
            )),
            StatusCode::UNAUTHORIZED
        );
    }
    assert!(lock(&auth.sign_ins).token_attempts.is_empty());
    let wrong = headers("127.0.0.1:6969", Some("guessed-token-0123456789abcdef"));
    for _ in 0..LOGIN_ATTEMPT_LIMIT {
        assert_eq!(
            status(auth.authorize(LOCAL_TOKEN, loopback(), &wrong, loopback())),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        status(auth.authorize(LOCAL_TOKEN, loopback(), &wrong, loopback())),
        StatusCode::TOO_MANY_REQUESTS
    );
    // A correct local token still authenticates and clears the counter, so a
    // burst of guesses cannot lock the legitimate operator out.
    let access = auth
        .authorize(
            LOCAL_TOKEN,
            loopback(),
            &headers("127.0.0.1:6969", Some(LOCAL_TOKEN)),
            loopback(),
        )
        .expect("local owner token authenticates after failed guesses");
    assert_eq!(access.audience, Audience::Local);
    assert_eq!(
        status(auth.authorize(LOCAL_TOKEN, loopback(), &wrong, loopback())),
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn local_multi_credential_guesses_count_against_the_token_throttle() {
    let auth = auth(false, Some(DEPLOYMENT_TOKEN));
    let mut headers = headers("127.0.0.1:6969", Some("guessed-token-0123456789abcdef"));
    headers.insert(
        SESSION_HEADER,
        "dummy-second-credential".parse().unwrap(),
    );
    for _ in 0..LOGIN_ATTEMPT_LIMIT {
        assert_eq!(
            status(auth.authorize(LOCAL_TOKEN, loopback(), &headers, loopback())),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        status(auth.authorize(LOCAL_TOKEN, loopback(), &headers, loopback())),
        StatusCode::TOO_MANY_REQUESTS,
        "a dummy second credential must not make local token guesses free"
    );
}

#[test]
fn expired_local_native_token_counts_once_against_the_token_throttle() {
    let auth = auth(false, Some(DEPLOYMENT_TOKEN));
    let session = "native-session-token-0123456789";
    lock(&auth.sign_ins).native.insert(
        session.into(),
        LoginSession {
            identity: Identity {
                provider: "basic",
                user: "fixture".into(),
                label: "fixture".into(),
                expires_at: unix_seconds(),
                verified: None,
                member: None,
            },
            audience: Audience::Local,
            expires: Instant::now() - Duration::from_secs(1),
            revoked: CancellationToken::new(),
        },
    );
    assert_eq!(
        status(auth.authorize(
            LOCAL_TOKEN,
            loopback(),
            &headers("127.0.0.1:6969", Some(session)),
            loopback()
        )),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        lock(&auth.sign_ins).token_attempts.len(),
        1,
        "an expired loopback native token counts once at the final local failure"
    );
}

#[test]
fn token_throttle_expires_with_the_window_without_sleeping() {
    let auth = auth(true, Some(DEPLOYMENT_TOKEN));
    let wrong = headers("192.168.1.10:6969", Some("guessed-token-0123456789abcdef"));
    {
        let mut sign_ins = lock(&auth.sign_ins);
        sign_ins.token_attempts = (0..LOGIN_ATTEMPT_LIMIT)
            .map(|_| Instant::now())
            .collect();
    }
    assert_eq!(
        status(auth.authorize(LOCAL_TOKEN, loopback(), &wrong, remote_peer())),
        StatusCode::TOO_MANY_REQUESTS
    );
    {
        let mut sign_ins = lock(&auth.sign_ins);
        sign_ins.token_attempts = (0..LOGIN_ATTEMPT_LIMIT)
            .map(|_| Instant::now() - Duration::from_secs(120))
            .collect();
    }
    assert_eq!(
        status(auth.authorize(LOCAL_TOKEN, loopback(), &wrong, remote_peer())),
        StatusCode::UNAUTHORIZED,
        "backdated attempts fall out of the window"
    );
    assert_eq!(lock(&auth.sign_ins).token_attempts.len(), 1);
}

#[test]
fn stock_desktop_socket_shares_the_token_throttle() {
    let mut auth = auth(false, Some(DEPLOYMENT_TOKEN));
    auth.published = Some(Published {
        host: "gateway.example.com".parse().unwrap(),
        origin: "https://gateway.example.com".into(),
        prefix: String::new(),
    });
    let mut socket_headers = headers("gateway.example.com", None);
    socket_headers.insert(header::ORIGIN, "file://".parse().unwrap());
    for _ in 0..LOGIN_ATTEMPT_LIMIT {
        assert!(
            auth.authorize_stock_desktop_socket(
                &socket_headers,
                loopback(),
                "guessed-token-0123456789abcdef",
            )
            .is_none()
        );
    }
    assert_eq!(lock(&auth.sign_ins).token_attempts.len(), LOGIN_ATTEMPT_LIMIT);
    assert!(
        auth.authorize_stock_desktop_socket(
            &socket_headers,
            loopback(),
            "guessed-token-0123456789abcdef",
        )
        .is_none()
    );
    assert_eq!(
        lock(&auth.sign_ins).token_attempts.len(),
        LOGIN_ATTEMPT_LIMIT,
        "throttled guesses are not recorded again"
    );
    assert!(
        auth.authorize_stock_desktop_socket(&socket_headers, loopback(), DEPLOYMENT_TOKEN)
            .is_some()
    );
    assert!(lock(&auth.sign_ins).token_attempts.is_empty());
}

#[test]
fn dashboard_session_token_length_is_enforced_in_all_modes() {
    // `resolve_dashboard_token` has no mode branch: the same 32-512 rule
    // applies whether the listener is local or remote.
    for (token, valid) in [
        ("x".repeat(31), false),
        ("x".repeat(32), true),
        ("x".repeat(512), true),
        ("x".repeat(513), false),
        (format!("{} {}", "x".repeat(15), "x".repeat(16)), false),
        (format!("{}é", "x".repeat(31)), false),
        (String::new(), false),
    ] {
        assert_eq!(
            validate_dashboard_session_token(&token).is_ok(),
            valid,
            "length {}",
            token.len()
        );
        assert_eq!(resolve_dashboard_token(&token, LOCAL_TOKEN).is_ok(), valid);
    }
    let error = validate_dashboard_session_token("short").unwrap_err();
    assert!(error.to_string().contains("32-512"), "{error}");
    assert!(
        resolve_dashboard_token(&"x".repeat(32), &"x".repeat(32)).is_err(),
        "the dashboard token must differ from the local owner token"
    );
}

#[cfg(unix)]
#[test]
fn dashboard_token_file_must_be_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dashboard.token");
    let token = "x".repeat(40);
    std::fs::write(&path, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let error = resolve_dashboard_token(&format!("file:{}", path.display()), LOCAL_TOKEN)
        .unwrap_err();
    assert!(error.to_string().contains("must be private"), "{error}");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        resolve_dashboard_token(&format!("file:{}", path.display()), LOCAL_TOKEN).unwrap(),
        token
    );
}

#[test]
fn native_sessions_require_authorization_with_or_without_a_deployment_token() {
    for deployment in [None, Some(DEPLOYMENT_TOKEN)] {
        let auth = auth(true, deployment);
        let session = "native-session-token-0123456789";
        lock(&auth.sign_ins).native.insert(
            session.into(),
            LoginSession {
                identity: Identity {
                    provider: "basic",
                    user: "fixture".into(),
                    label: "fixture".into(),
                    expires_at: unix_seconds() + 3_600,
                    verified: None,
                    member: None,
                },
                audience: Audience::Remote,
                expires: Instant::now() + Duration::from_secs(3_600),
                revoked: CancellationToken::new(),
            },
        );
        let access = auth
            .authorize(
                LOCAL_TOKEN,
                loopback(),
                &headers("192.168.1.10:6969", Some(session)),
                remote_peer(),
            )
            .expect("password-derived session authenticates a remote peer");
        assert_eq!(access.audience, Audience::Remote);
        assert_eq!(access.identity.provider, "basic");

        let mut custom = headers("192.168.1.10:6969", None);
        custom.insert(SESSION_HEADER, session.parse().unwrap());
        assert_eq!(
            status(auth.authorize(LOCAL_TOKEN, loopback(), &custom, remote_peer())),
            StatusCode::UNAUTHORIZED
        );
        custom.insert(header::AUTHORIZATION, "Basic Zm9vOmJhcg==".parse().unwrap());
        assert_eq!(
            status(auth.authorize(LOCAL_TOKEN, loopback(), &custom, remote_peer())),
            StatusCode::UNAUTHORIZED
        );
        if let Some(token) = deployment {
            custom.insert(SESSION_HEADER, token.parse().unwrap());
            assert!(
                auth.authorize(LOCAL_TOKEN, loopback(), &custom, remote_peer())
                    .is_ok()
            );
        }
    }
}

#[test]
fn remote_origins_must_match_the_addressed_authority() {
    let auth = auth(true, Some(DEPLOYMENT_TOKEN));
    let host = "192.168.1.10:6969";
    let matching = with_origin(
        headers(host, Some(DEPLOYMENT_TOKEN)),
        "http://192.168.1.10:6969",
    );
    assert_eq!(
        auth.audience(loopback(), &matching, remote_peer()).unwrap(),
        Audience::Remote
    );
    for origin in [
        "http://evil.example:6969",
        "http://192.168.1.10:7000",
        "null",
    ] {
        let mismatched = with_origin(headers(host, Some(DEPLOYMENT_TOKEN)), origin);
        assert_eq!(
            auth.audience(loopback(), &mismatched, remote_peer())
                .unwrap_err(),
            StatusCode::FORBIDDEN,
            "{origin} must not match {host}"
        );
    }
    // Host carries no scheme; a same-authority HTTPS origin is still the
    // same browser origin when TLS terminates in front of the gateway.
    let tls = with_origin(
        headers(host, Some(DEPLOYMENT_TOKEN)),
        "https://192.168.1.10:6969",
    );
    assert_eq!(
        auth.audience(loopback(), &tls, remote_peer()).unwrap(),
        Audience::Remote
    );
}

#[test]
fn loopback_local_token_behavior_is_unchanged() {
    for allow_remote in [false, true] {
        let auth = auth(allow_remote, Some(DEPLOYMENT_TOKEN));
        let local = headers("127.0.0.1:6969", Some(LOCAL_TOKEN));
        let access = auth
            .authorize(LOCAL_TOKEN, loopback(), &local, loopback())
            .expect("the local owner token still works over loopback");
        assert_eq!(access.audience, Audience::Local);
        assert_eq!(access.identity.provider, "loopback");
        assert_eq!(
            status(auth.authorize(
                LOCAL_TOKEN,
                loopback(),
                &headers("127.0.0.1:6969", None),
                loopback()
            )),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(auth.authorize(
                LOCAL_TOKEN,
                loopback(),
                &headers("127.0.0.1:6969", Some(DEPLOYMENT_TOKEN)),
                loopback()
            )),
            StatusCode::UNAUTHORIZED
        );
    }
}

#[test]
fn only_the_local_owner_and_deployment_token_can_change_providers() {
    let access = |provider: &'static str| Access {
        audience: Audience::Remote,
        identity: Identity {
            provider,
            user: "fixture".into(),
            label: "Fixture".into(),
            expires_at: 0,
            verified: None,
            member: None,
        },
        revoked: None,
        expires: None,
    };
    assert!(access("loopback").provider_admin());
    assert!(access("session-token").provider_admin());
    assert!(!access("basic").provider_admin());
}

#[test]
fn tickets_carry_the_provider_admin_scope_of_their_credential() {
    let tickets = Tickets::default();
    let native = tickets.issue_native().unwrap();
    assert!(
        tickets
            .redeem(&native, Audience::Local, "fixture", false)
            .unwrap()
            .provider_admin()
    );
    let read_only = tickets
        .issue(Audience::Remote, false, false, None, None, None, None, None)
        .unwrap();
    assert!(
        !tickets
            .redeem(&read_only, Audience::Remote, "fixture", false)
            .unwrap()
            .provider_admin()
    );
}

#[test]
fn remote_sign_in_without_a_public_url_is_refused_without_panicking() {
    let auth = auth(true, Some(DEPLOYMENT_TOKEN));
    let response = auth
        .publication(
            loopback(),
            &headers("192.168.1.10:6969", None),
            remote_peer(),
        )
        .err()
        .expect("no published authority is configured");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
