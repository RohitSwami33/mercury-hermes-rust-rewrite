//! How a provider request reaches the endpoint it names.
//!
//! A request carries a credential. An environment proxy is another process on the path, so it
//! is only worth adding a hop when the endpoint actually needs one. A plaintext endpoint on
//! this machine never does: the proxy can read the header, and it usually cannot reach a
//! loopback address, so the request fails on top of leaking. A remote endpoint keeps the
//! proxy, because reaching it may depend on one.

use reqwest::{ClientBuilder, Url};

/// True when the endpoint is this machine talking to itself in plaintext.
///
/// Only `http` counts: a TLS endpoint named `localhost` may still be a real name resolved by an
/// internal proxy, and its certificate decides whether the hop can read anything.
pub(crate) fn dials_itself(endpoint: &Url) -> bool {
    endpoint.scheme() == "http"
        && endpoint.host_str().is_some_and(|host| {
            // An IPv6 literal arrives bracketed.
            let host = host.trim_start_matches('[').trim_end_matches(']');
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        })
}

/// Give the builder the proxy behavior the endpoint calls for.
pub(crate) fn apply(builder: ClientBuilder, endpoint: &Url) -> ClientBuilder {
    if dials_itself(endpoint) {
        builder.no_proxy()
    } else {
        builder
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("fixture endpoint")
    }

    #[test]
    fn a_plaintext_endpoint_on_this_machine_is_dialed_directly() {
        for endpoint in [
            "http://127.0.0.1:8080/v1",
            "http://127.1.2.3:1234/v1",
            "http://[::1]:8080/v1",
            "http://localhost:1234/v1",
            "http://LOCALHOST/v1",
        ] {
            assert!(dials_itself(&url(endpoint)), "{endpoint}");
        }
    }

    #[test]
    fn every_other_endpoint_keeps_the_environment_proxy() {
        for endpoint in [
            // Reachable only through the proxy on many networks.
            "https://inference-api.nousresearch.com/v1",
            "http://192.168.1.20:8080/v1",
            "http://10.0.0.5:11434/v1",
            // TLS to a loopback name can still be an internal certificate and host.
            "https://localhost:8443/v1",
            "https://127.0.0.1/v1",
        ] {
            assert!(!dials_itself(&url(endpoint)), "{endpoint}");
        }
    }
}
