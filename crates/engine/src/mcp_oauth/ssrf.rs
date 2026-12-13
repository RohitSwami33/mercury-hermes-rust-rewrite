//! SSRF / DNS-steering / deadline / capped-JSON hardening for MCP OAuth.
//!
//! Extracted from `feat/b4-platform` (PR #432) as a standalone module:
//! classification helpers (`is_loopback_url`, `embedded_ipv4`,
//! `ip_is_loopback`, `ip_is_non_public`, `host_is_non_public`), DNS
//! validation (`resolve_host_addrs`, `validate_dns_targets`,
//! `validate_dns_real`), metadata/endpoint steering checks
//! (`endpoint_allowed`, `issuer_allowed`, `validate_discovered_endpoint`,
//! `validate_metadata_endpoints`), discovery deadlines
//! (`check_deadline`, `remaining`, `normalized_issuer`), and the bounded
//! JSON reader (`MAX_OAUTH_JSON_BYTES`, `json_capped`).
use super::*;

pub(crate) fn https(url: &str) -> Result<Url> {
    let url = Url::parse(url).context("Invalid OAuth URL")?;
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && is_loopback_url(&url)),
        "OAuth endpoints must use HTTPS"
    );
    Ok(url)
}

/// Whether `url` points at a loopback host (name or address form). The
/// single loopback definition for this module: every HTTPS-or-loopback
/// allowance goes through here so `::1`, `*.localhost`, and
/// IPv4-mapped loopback forms classify identically everywhere.
pub(crate) fn is_loopback_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else { return false };
    let host = host.trim_matches(|c| c == '[' || c == ']');
    if host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>().is_ok_and(ip_is_loopback)
}

/// The IPv4 address embedded in an IPv4-mapped (`::ffff:a.b.c.d`),
/// IPv4-compatible (`::a.b.c.d`), or 6to4 (`2002:<v4>::/16`) IPv6
/// address, when present. Classification must look through these
/// forms: the embedded IPv4 decides reachability, not the v6 wrapper.
pub(crate) fn embedded_ipv4(v6: &std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    let s = v6.segments();
    if s[..5] == [0; 5] && (s[5] == 0xffff || s[5] == 0) {
        return Some(std::net::Ipv4Addr::new(
            (s[6] >> 8) as u8,
            (s[6] & 0xff) as u8,
            (s[7] >> 8) as u8,
            (s[7] & 0xff) as u8,
        ));
    }
    if s[0] == 0x2002 {
        return Some(std::net::Ipv4Addr::new(
            (s[1] >> 8) as u8,
            (s[1] & 0xff) as u8,
            (s[2] >> 8) as u8,
            (s[2] & 0xff) as u8,
        ));
    }
    None
}

pub(crate) fn ip_is_loopback(ip: std::net::IpAddr) -> bool {
    ip.is_loopback()
        || embedded_ipv4(&match ip {
            std::net::IpAddr::V6(v6) => v6,
            std::net::IpAddr::V4(_) => return false,
        })
        .is_some_and(|v4| v4.is_loopback())
}

/// Whether `ip` is anything other than a public unicast destination:
/// loopback, private, link-local, multicast, unspecified, broadcast,
/// documentation, benchmarking, CGNAT, or reserved space, looking
/// through IPv4-mapped/compatible/6to4 IPv6 forms to the embedded IPv4.
pub(crate) fn ip_is_non_public(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, c, ..] = v4.octets();
            // 100.64.0.0/10 (CGNAT) is not covered by `is_private`.
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_multicast()
                || v4.is_unspecified() || v4.is_broadcast() || v4.is_documentation()
                || a == 0 // 0.0.0.0/8 "this host on this network"
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 IETF special (≈2 excepted addrs)
                || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
                || a >= 240 // 240.0.0.0/4 reserved (incl. broadcast)
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = embedded_ipv4(&v6) {
                return ip_is_non_public(std::net::IpAddr::V4(v4));
            }
            let s = v6.segments();
            v6.is_loopback() || v6.is_multicast() || v6.is_unspecified()
                || s[0] & 0xfe00 == 0xfc00 // unique-local fc00::/7
                || s[0] & 0xffc0 == 0xfe80 // link-local fe80::/10
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation 2001:db8::/32
        }
    }
}

/// Whether `url`'s host is private, link-local, loopback, or otherwise not a
/// public destination a discovered endpoint may be steered to. Hostname
/// hosts are refused only for the never-public name suffixes here; DNS
/// resolution ([`validate_dns_targets`]) classifies the addresses a
/// hostname actually resolves to.
pub(crate) fn host_is_non_public(url: &Url) -> bool {
    let Some(host) = url.host_str() else { return true };
    let host = host.trim_matches(|c| c == '[' || c == ']');
    let lowered = host.to_ascii_lowercase();
    if lowered == "localhost"
        || lowered.ends_with(".localhost")
        || lowered.ends_with(".local")
        || lowered.ends_with(".internal")
    {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(ip_is_non_public)
}

pub(crate) async fn resolve_host_addrs(
    host: String,
    port: u16,
) -> std::result::Result<Vec<std::net::IpAddr>, anyhow::Error> {
    let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
    Ok(addrs.into_iter().map(|addr| addr.ip()).collect())
}

/// Resolve every non-literal candidate host and refuse the set when any
/// address is non-public, so a public server's discovered endpoints
/// cannot be steered by DNS (rebinding, split-horizon) to loopback or
/// private space. Configured loopback servers keep their loopback
/// allowance and skip resolution entirely. The resolver is a parameter
/// so tests can stub resolution without a controllable DNS.
pub(crate) async fn validate_dns_targets<F, Fut>(
    targets: &[Url],
    configured: &Url,
    resolve: F,
) -> Result<()>
where
    F: Fn(String, u16) -> Fut,
    Fut: std::future::Future<
        Output = std::result::Result<Vec<std::net::IpAddr>, anyhow::Error>,
    >,
{
    if is_loopback_url(configured) {
        return Ok(());
    }
    let mut checked: Vec<String> = Vec::new();
    for url in targets {
        let Some(host) = url.host_str() else { continue };
        let host = host.trim_matches(|c| c == '[' || c == ']');
        if host.parse::<std::net::IpAddr>().is_ok() {
            continue; // literals are classified synchronously
        }
        let key = host.to_ascii_lowercase();
        if checked.contains(&key) {
            continue;
        }
        checked.push(key);
        let port = url
            .port()
            .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
        let addrs = resolve(host.to_owned(), port)
            .await
            .with_context(|| format!("OAuth endpoint host '{host}' could not be resolved"))?;
        ensure!(
            !addrs.is_empty() && addrs.iter().all(|ip| !ip_is_non_public(*ip)),
            "OAuth endpoint host '{host}' does not resolve to a public address"
        );
    }
    Ok(())
}

pub(crate) async fn validate_dns_real(targets: &[Url], configured: &Url) -> Result<()> {
    validate_dns_targets(targets, configured, |host, port| {
        resolve_host_addrs(host, port)
    })
    .await
}

/// Whether a metadata-derived endpoint may be used. Same-origin with the
/// discovered issuer is allowed over HTTPS (or loopback HTTP); a different
/// origin must be public HTTPS. Plain HTTP is allowed only when the
/// configured server URL itself is loopback and the endpoint is loopback
/// (local development stubs).
pub(crate) fn endpoint_allowed(endpoint: &Url, issuer: &Url, configured: &Url) -> bool {
    if !endpoint.username().is_empty() || endpoint.password().is_some() {
        return false;
    }
    if endpoint.origin() == issuer.origin() {
        return endpoint.scheme() == "https"
            || (endpoint.scheme() == "http" && is_loopback_url(endpoint));
    }
    if endpoint.scheme() == "https" && !host_is_non_public(endpoint) {
        return true;
    }
    endpoint.scheme() == "http" && is_loopback_url(configured) && is_loopback_url(endpoint)
}

/// The discovered issuer itself is held to the configured server's origin:
/// the same-origin exception must not let a public server point discovery
/// at a loopback or private issuer and then claim same-origin endpoints.
pub(crate) fn issuer_allowed(issuer: &Url, configured: &Url) -> bool {
    endpoint_allowed(issuer, configured, configured)
}

pub(crate) fn validate_discovered_endpoint(
    value: &str,
    issuer: &Url,
    configured: &Url,
    what: &str,
) -> Result<Url> {
    let url = Url::parse(value).with_context(|| format!("Invalid OAuth {what} endpoint"))?;
    ensure!(
        endpoint_allowed(&url, issuer, configured),
        "OAuth discovery returned an unacceptable {what} endpoint"
    );
    Ok(url)
}

/// Refuse discovery metadata whose endpoints steer the flow somewhere a
/// public server may not point it (loopback, private, or plain-HTTP
/// endpoints). Only string fields that are present are checked here;
/// missing endpoints fail at their point of use as before.
pub(crate) fn validate_metadata_endpoints(meta: &Value, issuer: &Url, configured: &Url) -> Result<()> {
    for (field, what) in [
        ("authorization_endpoint", "authorization"),
        ("token_endpoint", "token"),
        ("registration_endpoint", "registration"),
    ] {
        if let Some(value) = meta[field].as_str() {
            validate_discovered_endpoint(value, issuer, configured, what)?;
        }
    }
    Ok(())
}

pub(crate) fn check_deadline(deadline: std::time::Instant) -> Result<()> {
    ensure!(std::time::Instant::now() < deadline, "OAuth discovery timed out");
    Ok(())
}

pub(crate) fn remaining(deadline: std::time::Instant) -> Result<Duration> {
    check_deadline(deadline)?;
    Ok(deadline - std::time::Instant::now())
}

/// Issuer identity for exact `iss` binding: the full normalized issuer
/// URL (scheme, host, and path), with trailing slashes dropped. URL
/// parsing itself normalizes case and default ports, so string equality
/// after this normalization is exact issuer equality.
pub(crate) fn normalized_issuer(url: &Url) -> String {
    url.as_str().trim_end_matches('/').to_owned()
}

/// Largest OAuth JSON body read into memory. Discovery, registration,
/// and token responses are small documents; anything bigger is refused
/// instead of buffered unboundedly.
pub(crate) const MAX_OAUTH_JSON_BYTES: usize = 128 * 1024;

/// Read a response body under [`MAX_OAUTH_JSON_BYTES`] and parse it as
/// JSON. The declared content length is refused up front and the
/// streamed chunks are counted, so chunked or misdeclared oversized
/// bodies never materialize in memory either.
pub(crate) async fn json_capped(mut response: reqwest::Response) -> Result<Value> {
    ensure!(
        response
            .content_length()
            .is_none_or(|len| len <= MAX_OAUTH_JSON_BYTES as u64),
        "OAuth response too large"
    );
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            body.len() + chunk.len() <= MAX_OAUTH_JSON_BYTES,
            "OAuth response too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body)?)
}
