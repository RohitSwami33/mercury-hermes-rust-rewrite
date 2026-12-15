//! SSRF / DNS / capped-JSON / discovery boundary tests.
//!
//! Pulled from `origin/feat/b4-platform:crates/engine/src/mcp_oauth/tests.rs`
//! (PR #432) and extended with boundary cases that kill every SSRF/cap mutant
//! flagged on #432. These tests are pure unit tests: no network except the
//! loopback stub servers and the `validate_dns_real("localhost")` case.
use super::*;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr { IpAddr::V4(Ipv4Addr::new(a, b, c, d)) }

// ---------------------------------------------------------------------------
// 1. embedded_ipv4 — non-symmetric octets catch `>>`/`<<`, `&`/`|`, `&`/`^`.
// ---------------------------------------------------------------------------
#[test]
fn embedded_ipv4_mapped_and_compatible_non_symmetric() {
    // ::ffff:192.168.1.2 -> segments [0,0,0,0,0,0xffff, 0xC0A8, 0x0102]
    let v6: Ipv6Addr = "::ffff:192.168.1.2".parse().unwrap();
    assert_eq!(embedded_ipv4(&v6), Some(Ipv4Addr::new(192, 168, 1, 2)));
    // ::10.20.30.40 (IPv4-compatible) -> segments [0,0,0,0,0,0, 0x0A14, 0x1E28]
    let v6: Ipv6Addr = "::10.20.30.40".parse().unwrap();
    assert_eq!(v6.segments()[6], 0x0A14, "precondition: 10.20 packs to 0x0A14");
    assert_eq!(v6.segments()[7], 0x1E28, "precondition: 30.40 packs to 0x1E28");
    assert_eq!(embedded_ipv4(&v6), Some(Ipv4Addr::new(10, 20, 30, 40)));
    // A `>>`-vs-`<<` or `&`-vs-`|`/`^` mutant in either byte extraction
    // changes at least one octet above (192/168/1/2 and 10/20/30/40 are
    // all distinct and none is a palindrome of its byte-swapped form).
}

#[test]
fn embedded_ipv4_6to4_non_symmetric() {
    // 2002:0a14:1e28::1 -> embedded 10.20.30.40
    let v6: Ipv6Addr = "2002:0a14:1e28::1".parse().unwrap();
    assert_eq!(embedded_ipv4(&v6), Some(Ipv4Addr::new(10, 20, 30, 40)));
    // Distinct-octet 6to4: 2002:c0a8:0102::1 -> 192.168.1.2
    let v6: Ipv6Addr = "2002:c0a8:0102::1".parse().unwrap();
    assert_eq!(embedded_ipv4(&v6), Some(Ipv4Addr::new(192, 168, 1, 2)));
}

#[test]
fn embedded_ipv4_negative_cases() {
    // Documentation range has no embedded IPv4.
    assert_eq!(embedded_ipv4(&"2001:0db8::1".parse::<Ipv6Addr>().unwrap()), None);
    // [0,0,0,0,1,0xffff,...]: s[5] == 0xffff but s[0..5] != [0;5] -> None.
    let v6 = Ipv6Addr::new(0, 0, 0, 0, 1, 0xffff, 0x0A14, 0x1E28);
    assert_eq!(embedded_ipv4(&v6), None);
    // Plain loopback / ULA / link-local / public have no embedded form
    // (unless 6to4/mapped/compatible).
    assert_eq!(embedded_ipv4(&"::1".parse::<Ipv6Addr>().unwrap()), Some(Ipv4Addr::new(0, 0, 0, 1)));
    assert_eq!(embedded_ipv4(&"fd00::1".parse::<Ipv6Addr>().unwrap()), None);
    assert_eq!(embedded_ipv4(&"fe80::1".parse::<Ipv6Addr>().unwrap()), None);
    assert_eq!(embedded_ipv4(&"2606:2800:220:1:248:1893:25c8:1946".parse::<Ipv6Addr>().unwrap()), None);
}

// ---------------------------------------------------------------------------
// 2. ip_is_non_public — both sides of EVERY branch boundary.
// ---------------------------------------------------------------------------
#[test]
fn ip_is_non_public_v4_branch_boundaries() {
    let cases: &[(IpAddr, bool, &str)] = &[
        // loopback / private / link-local / multicast / unspecified / broadcast
        (v4(127, 0, 0, 1), true, "127/8 loopback"),
        (v4(10, 0, 0, 1), true, "10/8 private"),
        (v4(172, 16, 0, 1), true, "172.16/12 private"),
        (v4(172, 31, 255, 255), true, "172.31 private edge"),
        (v4(172, 32, 0, 1), false, "172.32 public neighbor"),
        (v4(192, 168, 1, 1), true, "192.168/16 private"),
        (v4(169, 254, 1, 1), true, "169.254 link-local"),
        (v4(224, 0, 0, 1), true, "224 multicast"),
        (v4(0, 0, 0, 0), true, "unspecified"),
        (v4(255, 255, 255, 255), true, "broadcast (also >=240)"),
        // 0.0.0.0/8
        (v4(0, 1, 2, 3), true, "0/8 this-host"),
        // CGNAT 100.64.0.0/10: non-public inside, public neighbors outside.
        (v4(100, 64, 0, 1), true, "CGNAT low edge"),
        (v4(100, 127, 255, 255), true, "CGNAT high edge"),
        (v4(100, 63, 255, 255), false, "just below CGNAT"),
        (v4(100, 128, 0, 1), false, "just above CGNAT"),
        (v4(100, 63, 0, 1), false, "below CGNAT"),
        // 192.0.0.0/24
        (v4(192, 0, 0, 1), true, "192.0.0/24"),
        (v4(192, 0, 0, 255), true, "192.0.0/24 high"),
        (v4(192, 0, 1, 1), false, "192.0.1 public neighbor"),
        (v4(192, 0, 2, 1), true, "192.0.2 documentation TEST-NET-1"),
        // 198.18.0.0/15 benchmarking: 18 and 19 only.
        (v4(198, 18, 0, 1), true, "benchmarking 18"),
        (v4(198, 19, 255, 255), true, "benchmarking 19 high"),
        (v4(198, 20, 0, 1), false, "198.20 public neighbor"),
        (v4(198, 17, 0, 1), false, "198.17 public neighbor"),
        // 240.0.0.0/4 reserved: a >= 240.
        (v4(240, 0, 0, 1), true, "reserved 240"),
        (v4(255, 0, 0, 1), true, "reserved 255"),
        (v4(239, 255, 255, 255), true, "239 multicast (224/4 includes 239)"),
        (v4(199, 0, 0, 1), false, "199 public"),
        // Plain public.
        (v4(8, 8, 8, 8), false, "8.8.8.8 public"),
        (v4(93, 184, 216, 34), false, "example.com public"),
        (v4(1, 1, 1, 1), false, "1.1.1.1 public"),
    ];
    for (ip, expected, label) in cases {
        assert_eq!(ip_is_non_public(*ip), *expected, "{label}: {ip}");
    }
}

#[test]
fn ip_is_non_public_v6_branch_boundaries() {
    let cases: &[(IpAddr, bool, &str)] = &[
        ("::1".parse().unwrap(), true, "v6 loopback"),
        ("::".parse().unwrap(), true, "v6 unspecified"),
        ("ff02::1".parse().unwrap(), true, "v6 multicast"),
        ("fc00::1".parse().unwrap(), true, "ULA fc00"),
        ("fd00::1".parse().unwrap(), true, "ULA fd12 edge (fc00/7)"),
        ("fdff::1".parse().unwrap(), true, "ULA high edge"),
        ("fe80::1".parse().unwrap(), true, "link-local fe80"),
        ("febf::1".parse().unwrap(), true, "link-local high edge fe80/10"),
        ("2001:0db8::1".parse().unwrap(), true, "documentation 2001:db8"),
        ("2001:0db8:ffff::1".parse().unwrap(), true, "documentation /32 interior"),
        ("2001:0db9::1".parse().unwrap(), false, "2001:db9 public neighbor"),
        ("2001:db8::1".parse().unwrap(), true, "documentation short form"),
        // IPv4-mapped forms classify by the embedded IPv4.
        ("::ffff:127.0.0.1".parse().unwrap(), true, "mapped loopback"),
        ("::ffff:10.0.0.1".parse().unwrap(), true, "mapped private"),
        ("::ffff:8.8.8.8".parse().unwrap(), false, "mapped public"),
        ("::ffff:100.64.0.1".parse().unwrap(), true, "mapped CGNAT"),
        // 6to4 forms classify by the embedded IPv4.
        ("2002:7f00:0001::1".parse().unwrap(), true, "6to4 loopback 127.0.0.1"),
        ("2002:0808:0808::1".parse().unwrap(), false, "6to4 public 8.8.8.8"),
        ("64:ff9b::a00:1".parse().unwrap(), true, "translated private v4"),
        ("2001:0::1".parse().unwrap(), true, "Teredo"),
        ("2001:01ff::1".parse().unwrap(), true, "IETF special-range upper edge"),
        ("2001:0200::1".parse().unwrap(), false, "IETF special-range public neighbor"),
        ("3fff:0fff::1".parse().unwrap(), true, "documentation 3fff::/20 upper edge"),
        ("3fff:1000::1".parse().unwrap(), false, "documentation 3fff::/20 public neighbor"),
        // Plain public v6.
        ("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap(), false, "public v6"),
        ("2001:4860:4860::8888".parse().unwrap(), false, "public v6 dns"),
    ];
    for (ip, expected, label) in cases {
        assert_eq!(ip_is_non_public(*ip), *expected, "{label}: {ip}");
    }
    // Direct IpAddr forms required by the brief.
    assert!(ip_is_non_public("::ffff:127.0.0.1".parse().unwrap()));
    assert!(ip_is_non_public(v4(127, 0, 0, 1)));
    assert!(!ip_is_non_public(v4(8, 8, 8, 8)));
}

// ---------------------------------------------------------------------------
// 3. host_is_non_public — suffixes, missing host, literals vs public host.
// ---------------------------------------------------------------------------
#[test]
fn host_is_non_public_suffixes_and_forms() {
    for url in [
        "https://foo.internal/token",
        "https://internal/token", // bare "internal" has no dot-suffix; ends_with(".internal") is false
        "https://a.b.internal/token",
        "https://printer.local/token",
        "https://localhost/token",
        "https://sub.localhost/token",
        "https://127.0.0.1/token",
        "https://10.0.0.5/token",
        "https://169.254.169.254/token",
        "https://100.64.0.1/token",
        "https://[::1]/token",
        "https://[fd00::1]/token",
        "https://[fe80::1]/token",
        "https://[::ffff:127.0.0.1]/token",
        "https://[2001:db8::1]/token",
        "https://0.0.0.0/token",
    ] {
        // "https://internal/token" is NOT caught by the ".internal" suffix
        // rule (no leading dot) and is not an IP literal; it classifies
        // public here and is caught (if at all) by DNS resolution. Pin the
        // actual behavior so a suffix mutant cannot hide.
        let expected = url != "https://internal/token";
        assert_eq!(host_is_non_public(&Url::parse(url).unwrap()), expected, "{url}");
    }
    for url in [
        "https://api.example.com/token",
        "https://8.8.8.8/token",
        "https://[::ffff:8.8.8.8]/token",
        "https://[2606:2800:220:1:248:1893:25c8:1946]/token",
        "https://100.63.255.255/token",
        "https://192.0.1.1/token",
        "https://198.20.0.1/token",
    ] {
        assert!(!host_is_non_public(&Url::parse(url).unwrap()), "{url} must be public");
    }
    // Missing host: the genuinely host-less `mailto:` form has
    // `host_str() == None` and fails closed (`host_is_non_public` returns
    // `true`). Pin this so a mutant flipping the `None` arm cannot hide.
    // (`Url::parse("https:///token")` instead treats "token" as the host,
    // so it is not a host-less case at all.)
    let no_host = Url::parse("mailto:someone@example.com").unwrap();
    assert_eq!(no_host.host_str(), None);
    assert!(host_is_non_public(&no_host), "host-less URL must be non-public (fail closed)");
}

// ---------------------------------------------------------------------------
// 4. validate_dns_targets / validate_dns_real.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn validate_dns_targets_loopback_configured_allows_loopback() {
    let local = Url::parse("http://127.0.0.1:1234/mcp").unwrap();
    let targets = vec![Url::parse("http://127.0.0.1:9999/token").unwrap()];
    // Explicit loopback destinations do not use the system resolver.
    validate_dns_targets(&targets, &local, |_host: String, _port: u16| async move {
        std::result::Result::<Vec<IpAddr>, anyhow::Error>::Err(anyhow::anyhow!("must not be called"))
    })
    .await
    .unwrap();
    // Reserved localhost names are pinned to loopback by the HTTP client.
    let targets = vec![Url::parse("http://localhost:9999/token").unwrap()];
    validate_dns_targets(&targets, &local, |_host: String, _port: u16| async move {
        std::result::Result::<Vec<IpAddr>, anyhow::Error>::Err(anyhow::anyhow!("must not be called"))
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn discovery_resolves_each_domain_once_and_skips_ip_literals() {
    let configured = Url::parse("https://mcp.example.com/mcp").unwrap();
    let targets = [
        Url::parse("https://[2606:2800:220:1:248:1893:25c8:1946]/token").unwrap(),
        Url::parse("https://93.184.216.34/token").unwrap(),
        Url::parse("https://auth.example.com:8443/authorize").unwrap(),
        Url::parse("https://AUTH.example.com:8443/token").unwrap(),
        Url::parse("https://issuer.example.com/token").unwrap(),
    ];
    let calls = std::cell::Cell::new(0);
    validate_dns_targets(&targets, &configured, |host, port| {
        match host.as_str() {
            "auth.example.com" => assert_eq!(port, 8443),
            "issuer.example.com" => assert_eq!(port, 443),
            _ => panic!("unexpected DNS target {host}"),
        }
        calls.set(calls.get() + 1);
        async { Ok(vec![v4(93, 184, 216, 34)]) }
    }).await.unwrap();
    assert_eq!(calls.get(), 2);
}

#[tokio::test]
async fn validate_dns_targets_public_configured_refuses_non_public() {
    let configured = Url::parse("https://mcp.example.com/mcp").unwrap();
    let targets = vec![Url::parse("https://sneaky.example.com/token").unwrap()];
    for (addrs, label) in [
        (vec![v4(127, 0, 0, 1)], "loopback"),
        (vec![v4(10, 0, 0, 1)], "private"),
        (vec![v4(169, 254, 169, 254)], "metadata link-local"),
        (vec![v4(8, 8, 8, 8), v4(127, 0, 0, 1)], "mixed public+loopback"),
        (vec![v4(127, 0, 0, 1), v4(8, 8, 8, 8)], "mixed loopback+public"),
        (vec!["::ffff:127.0.0.1".parse().unwrap()], "mapped loopback"),
        (vec![v4(100, 64, 0, 1)], "CGNAT"),
        (Vec::<IpAddr>::new(), "empty resolution"),
    ] {
        let owned = addrs.clone();
        let refused = validate_dns_targets(&targets, &configured, move |_host: String, _port: u16| {
            let owned = owned.clone();
            async move { Ok(owned) }
        })
        .await;
        assert!(refused.is_err(), "{label} must be refused");
    }
    // All-public resolution succeeds.
    let public = vec![v4(93, 184, 216, 34), "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()];
    validate_dns_targets(&targets, &configured, move |_host: String, _port: u16| {
        let public = public.clone();
        async move { Ok(public) }
    })
    .await
    .unwrap();
    // Resolver failure is refused (with context), never allowed through.
    let refused = validate_dns_targets(&targets, &configured, |_host: String, _port: u16| async move {
        std::result::Result::<Vec<IpAddr>, anyhow::Error>::Err(anyhow::anyhow!("nxdomain"))
    })
    .await;
    assert!(refused.is_err(), "resolution failure must be refused");
}

#[tokio::test]
async fn loopback_configuration_does_not_exempt_non_loopback_discovery() {
    let configured = Url::parse("http://127.0.0.1:4444/mcp").unwrap();
    let targets = [Url::parse("https://oauth.example/token").unwrap()];
    let refused = validate_dns_targets(&targets, &configured, |_, _| async {
        Ok(vec![v4(10, 0, 0, 1)])
    })
    .await;
    assert!(refused.is_err());
}

#[tokio::test]
async fn validate_dns_real_localhost_refused_for_public_configured() {
    let local_addrs = resolve_host_addrs("127.0.0.1".into(), 443).await.unwrap();
    assert_eq!(local_addrs, [v4(127, 0, 0, 1)]);
    // Directly call the real resolver path with a public configured server:
    // `localhost` resolves to loopback and must be refused. This kills
    // mutants that short-circuit validate_dns_real or skip the check.
    let configured = Url::parse("https://mcp.example.com/mcp").unwrap();
    let targets = vec![Url::parse("https://localhost/token").unwrap()];
    let refused = validate_dns_real(&targets, &configured).await;
    assert!(refused.is_err(), "localhost must be refused for a public configured server: {refused:?}");
    // A loopback deployment uses the pinned local addresses.
    let local = Url::parse("http://127.0.0.1:1234/mcp").unwrap();
    validate_dns_real(&targets, &local).await.unwrap();
}

// ---------------------------------------------------------------------------
// 5. endpoint_allowed — public-configured refusal + loopback allowance.
// ---------------------------------------------------------------------------
#[test]
fn endpoint_allowed_public_configured_refuses_non_public() {
    let configured = Url::parse("https://mcp.example.com/mcp").unwrap();
    let issuer = Url::parse("https://auth.example.com").unwrap();
    for bad in [
        "http://127.0.0.1:9999/token",
        "https://127.0.0.1/token",
        "http://localhost:9999/token",
        "https://localhost/token",
        "https://10.0.0.5/token",
        "https://192.168.1.5/token",
        "https://169.254.169.254/latest/token",
        "https://[fd00::1]/token",
        "https://[fe80::1]/token",
        "https://[::ffff:127.0.0.1]/token",
        "https://[::ffff:10.0.0.1]/token",
        "https://[2001:db8::1]/token",
        "https://foo.internal/token",
        "https://printer.local/token",
        "http://auth.example.com/token", // plaintext, cross-origin
        "http://other.example.net/token",
        "https://user@auth.example.com/token",
        "https://user:pass@auth.example.com/token",
    ] {
        let endpoint = Url::parse(bad).unwrap();
        assert!(!endpoint_allowed(&endpoint, &issuer, &configured), "{bad} must be refused");
    }
    for good in [
        "https://auth.example.com/token",      // same-origin HTTPS
        "https://other.example.net/token",     // cross-origin public HTTPS
        "https://auth.example.com:8443/token", // same host, explicit port (origin differs, still public HTTPS)
    ] {
        let endpoint = Url::parse(good).unwrap();
        assert!(endpoint_allowed(&endpoint, &issuer, &configured), "{good} must be allowed");
    }
}

#[test]
fn endpoint_allowed_loopback_configured_allows_loopback() {
    let local = Url::parse("http://127.0.0.1:1234/mcp").unwrap();
    let local_issuer = Url::parse("http://127.0.0.1:1234").unwrap();
    for good in [
        "http://127.0.0.1:1234/token",
        "http://127.0.0.1:9999/token",
        "http://localhost:9999/token",
        "http://[::1]:9999/token",
    ] {
        let endpoint = Url::parse(good).unwrap();
        assert!(endpoint_allowed(&endpoint, &local_issuer, &local), "{good} must be allowed for loopback server");
    }
    let secure = Url::parse("https://localhost:1234/mcp").unwrap();
    let token = secure.join("/token").unwrap();
    assert!(endpoint_allowed(&token, &secure, &secure));
    for other in ["https://localhost:1235/token", "ftp://localhost:1234/token"] {
        assert!(!endpoint_allowed(&Url::parse(other).unwrap(), &secure, &secure));
    }
    // Plain HTTP to a public host is still refused even for loopback servers
    // (only loopback HTTP is excepted).
    let endpoint = Url::parse("http://example.com/token").unwrap();
    assert!(!endpoint_allowed(&endpoint, &local_issuer, &local));
    // HTTPS public endpoint is fine for a loopback-configured server too.
    let endpoint = Url::parse("https://auth.example.com/token").unwrap();
    assert!(endpoint_allowed(&endpoint, &local_issuer, &local));
}

#[test]
fn authorization_binds_the_pkce_challenge_and_only_advertised_scopes() {
    let issuer = Url::parse("https://auth.example.com").unwrap();
    let configured = Url::parse("https://mcp.example.com/mcp").unwrap();
    for (scopes, expected) in [(json!(["read","write"]), Some("read write")), (json!([]), None)] {
        let meta = json!({
            "authorization_endpoint":"https://auth.example.com/authorize",
            "scopes_supported":scopes
        });
        let url = authorization_url(&meta, &issuer, &configured, "client", "http://127.0.0.1:9000/",
            &"A".repeat(43), "state", configured.as_str()).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["code_challenge"], "DwBzhbb51LfusnSGBa_hqYSgo7-j8BTQnip4TOnlzRo");
        assert_eq!(query.get("scope").map(String::as_str), expected);
        assert_eq!(query["resource"], configured.as_str());
    }
}

#[tokio::test]
async fn registration_distinguishes_omitted_secrets_and_rejects_redirect_responses() {
    use axum::{Json, Router, http::StatusCode, routing::post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let app = Router::new()
        .route("/issued", post(|| async { Json(json!({"client_id":"app","client_secret":"issued"})) }))
        .route("/empty", post(|| async { Json(json!({"client_id":"app","client_secret":""})) }))
        .route("/redirect", post(|| async { (StatusCode::FOUND, Json(json!({"client_id":"ignored"}))) }));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let http = client().unwrap();
    for path in ["issued", "empty", "redirect"] {
        let meta = json!({"registration_endpoint":base.join(path).unwrap().as_str()});
        let result = register_client(&http, &meta, &base, &base, "http://127.0.0.1:9000/",
            std::time::Instant::now() + DISCOVERY_BUDGET).await;
        if path == "redirect" {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap(), ("app".to_owned(), (path == "issued").then(|| "issued".to_owned())));
        }
    }
    task.abort();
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
    let meta = json!({
        "token_endpoint": "https://auth.example.com/token",
        "registration_endpoint": "http://127.0.0.1:9999/register",
    });
    assert!(validate_metadata_endpoints(&meta, &issuer, &configured).is_err());
    for good in ["https://auth.example.com/token", "https://other.example.net/token"] {
        let meta = json!({"token_endpoint": good});
        assert!(
            validate_metadata_endpoints(&meta, &issuer, &configured).is_ok(),
            "token endpoint {good} must be accepted"
        );
    }
    assert!(!issuer_allowed(&Url::parse("http://127.0.0.1:9999").unwrap(), &configured));
    assert!(!issuer_allowed(&Url::parse("https://127.0.0.1").unwrap(), &configured));
    assert!(issuer_allowed(&Url::parse("https://auth.example.com").unwrap(), &configured));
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

#[test]
fn oauth_loopback_classification_is_unified() {
    for url in [
        "http://127.0.0.1:9999/token",
        "http://[::1]:9999/token",
        "http://localhost:9999/token",
        "http://app.localhost:9999/token",
        "http://app.LOCALHOST.:9999/token",
        "http://[::ffff:127.0.0.1]:9999/token",
    ] {
        assert!(https(url).is_ok(), "{url} must be accepted as loopback");
        assert!(is_loopback_url(&Url::parse(url).unwrap()), "{url}");
    }
    for url in [
        "ftp://127.0.0.1/token",
        "http://[::ffff:10.0.0.1]/token",
        "http://[2002:7f00:1::1]/token",
        "http://example.com/token",
        "https://[fd00::1]/token",
        "https://printer.local./token",
        "https://user@auth.example.com/token",
        "https://:password@auth.example.com/token",
    ] {
        assert!(https(url).is_err(), "{url} must be refused");
    }
    assert!(https("https://auth.example.com/token").is_ok());
}

// ---------------------------------------------------------------------------
// 6. MAX_OAUTH_JSON_BYTES — 2048-byte body SUCCEEDS (kills `128 + 1024`),
//    and `128 * 1024 + 1` refuses.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn json_capped_accepts_2048_bytes_and_refuses_over_cap() {
    use axum::{Router, routing::get};
    // Pin the constant itself: a `128 + 1024` mutant changes its value.
    assert_eq!(MAX_OAUTH_JSON_BYTES, 128 * 1024);
    assert_eq!(MAX_OAUTH_JSON_BYTES, 131_072);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    // A valid JSON body of exactly 2048 bytes: {"data":"xxx...","ok":true}
    // padded so the serialized length is 2048. 2048 > 1152 (the mutant cap)
    // and < 131072 (the real cap), so it must SUCCEED.
    let mk_body = |total: usize| -> String {
        let skeleton = r#"{"ok":true,"data":""}"#;
        let pad = total - skeleton.len();
        let body = format!(r#"{{"ok":true,"data":"{}"}}"#, "x".repeat(pad));
        assert_eq!(body.len(), total, "precondition: body is exactly {total} bytes");
        body
    };
    let body_2048 = mk_body(2048);
    let body_at_cap = mk_body(MAX_OAUTH_JSON_BYTES);
    let body_over_cap = format!(r#"{{"ok":true,"data":"{}"}}"#, "x".repeat(MAX_OAUTH_JSON_BYTES + 1 - r#"{"ok":true,"data":""}"#.len()));
    assert_eq!(body_over_cap.len(), MAX_OAUTH_JSON_BYTES + 1);
    let app = Router::new()
        .route("/b2048", get({
            let b = body_2048.clone();
            move || { let b = b.clone(); async move { b } }
        }))
        .route("/atcap", get({
            let b = body_at_cap.clone();
            move || { let b = b.clone(); async move { b } }
        }))
        .route("/overcap", get({
            let b = body_over_cap.clone();
            move || { let b = b.clone(); async move { b } }
        }))
        .route("/small", get(|| async { axum::Json(json!({"ok": true})) }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });

    let http = client().unwrap();
    // 2048-byte valid JSON succeeds — kills the `128 * 1024 -> 128 + 1024`
    // mutant (cap 1152 would refuse this).
    let response = http.get(format!("{base}/b2048")).send().await.unwrap();
    let value = json_capped(response).await.unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["data"].as_str().unwrap().len(), 2048 - r#"{"ok":true,"data":""}"#.len());
    // Exactly at cap succeeds.
    let response = http.get(format!("{base}/atcap")).send().await.unwrap();
    assert_eq!(json_capped(response).await.unwrap()["ok"], true);
    // Cap + 1 refuses.
    let response = http.get(format!("{base}/overcap")).send().await.unwrap();
    let error = json_capped(response).await.unwrap_err();
    assert!(error.to_string().contains("too large"), "{error}");
    // Small body still works.
    let response = http.get(format!("{base}/small")).send().await.unwrap();
    assert_eq!(json_capped(response).await.unwrap()["ok"], true);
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
    // check_deadline / remaining boundary: past deadline errors, future ok.
    assert!(check_deadline(std::time::Instant::now() - Duration::from_millis(1)).is_err());
    assert!(check_deadline(std::time::Instant::now() + Duration::from_secs(5)).is_ok());
    assert!(remaining(std::time::Instant::now() - Duration::from_millis(1)).is_err());
    assert!(remaining(std::time::Instant::now() + Duration::from_secs(5)).is_ok());
}

#[test]
fn normalized_issuer_strips_trailing_slashes_only() {
    assert_eq!(normalized_issuer(&Url::parse("https://auth.example.com/").unwrap()), "https://auth.example.com");
    assert_eq!(normalized_issuer(&Url::parse("https://auth.example.com").unwrap()), "https://auth.example.com");
    assert_eq!(normalized_issuer(&Url::parse("https://auth.example.com/tenant/").unwrap()), "https://auth.example.com/tenant");
    assert_eq!(normalized_issuer(&Url::parse("https://auth.example.com/tenant").unwrap()), "https://auth.example.com/tenant");
    assert_ne!(
        normalized_issuer(&Url::parse("https://auth.example.com/tenant").unwrap()),
        normalized_issuer(&Url::parse("https://auth.example.com/other").unwrap())
    );
}
