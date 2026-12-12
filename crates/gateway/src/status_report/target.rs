use reqwest::{
    Client, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use std::{
    fs::{self, File, OpenOptions},
    path::Path,
    time::Duration,
};

use super::schedule::Reply;

// Neither the destination nor its credential belongs in diagnostics.
pub(super) struct Target {
    url: Url,
    authorization: HeaderValue,
}

impl Target {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let (scheme, rest) = raw.split_once("://")?;
        let authority = rest.split(['/', '?', '#']).next()?;
        if !scheme.eq_ignore_ascii_case("https")
            || authority.is_empty()
            || authority.contains('@')
            || raw.contains('\\')
            || raw.chars().any(char::is_control)
        {
            return None;
        }
        let mut url = Url::parse(raw).ok()?;
        if url.host().is_none() || url.port() == Some(0) {
            return None;
        }
        let mut routing = Vec::new();
        let mut token = None;
        for pair in url.query()?.split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if key == "t" {
                if token.is_some() {
                    return None;
                }
                // A literal plus in a bearer credential is not a form-encoded space.
                let decoded = percent_encoding::percent_decode_str(value)
                    .decode_utf8()
                    .ok()?;
                let data = decoded.trim_end_matches('=');
                if data.is_empty()
                    || !data
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
                {
                    return None;
                }
                let mut header = HeaderValue::from_str(&format!("Bearer {decoded}")).ok()?;
                header.set_sensitive(true);
                token = Some(header);
            } else {
                // An encoded duplicate must not deliver a second credential in the URL.
                if percent_encoding::percent_decode_str(key).eq(b"t".iter().copied()) {
                    return None;
                }
                routing.push(pair);
            }
        }
        let query = routing.join("&");
        url.set_query((!query.is_empty()).then_some(&query));
        url.set_fragment(None);
        Some(Self {
            url,
            authorization: token?,
        })
    }

    pub(super) fn try_lease(&self, dir: &Path) -> std::io::Result<File> {
        fs::create_dir_all(dir)?;
        let key = blake3::hash(self.url.as_str().as_bytes()).to_hex();
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(key.as_str()))?;
        file.try_lock()?;
        Ok(file)
    }

    pub(super) async fn post(&self, client: &Client, body: &[u8], limit: Duration) -> Reply {
        let result = client
            .post(self.url.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_vec())
            .timeout(limit)
            .send()
            .await;
        match result {
            Ok(response) => Reply::from_headers(response.status().as_u16(), response.headers()),
            Err(_) => Reply::Failed,
        }
    }
}

pub(super) fn client() -> reqwest::ClientBuilder {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(0)
        .user_agent("mercury-gateway-status-report/1")
}
