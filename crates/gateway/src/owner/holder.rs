//! Which private owner holds the address a gateway could not bind.
//!
//! A startup bind failure is diagnosed once. When the OS reports the address as
//! in use, the failure also asks this installation's private control sockets
//! whether one of its own Mercury owners is the listener that overlaps the
//! address. The answer is accepted only from an owner that identifies itself on
//! its own home-derived socket (same OS user, same profile) and advertises a
//! listener that takes the requested address in the same address family.
//! Everything else stays a plain occupied-address diagnostic: an unrelated
//! process, an unverifiable or foreign listener, and a bind failure that is not
//! an address conflict keep their own wording.
//!
//! The address a reply proves is the bound listener, not the origin clients
//! dial: a wildcard bind is published as a loopback origin, so only the bound
//! address shows that it takes every address of its family. A profile mounted on
//! a shared gateway host listens through the host's listener, which stopping or
//! draining that profile does not release.
use super::{profile_id, query};
use serde_json::Value;
use std::{
    fs,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::timeout;

/// An owner answers `resolve-profile` immediately; a hung or foreign endpoint
/// must not delay a startup error beyond this.
const PROBE_TIMEOUT: Duration = Duration::from_millis(700);
/// A damaged profile store must not turn a startup error into a directory walk.
const MAX_CANDIDATES: usize = 32;

/// The private Mercury owner whose listener overlaps a failed bind.
#[derive(Debug)]
pub(crate) struct AddressHolder {
    pub profile: String,
    pub origin: String,
    pub state: String,
    pub accepting_work: bool,
    /// The listener belongs to a shared gateway host, so draining this profile
    /// does not release it.
    pub shared: bool,
}

impl AddressHolder {
    fn readiness(&self) -> String {
        if self.accepting_work {
            format!("state: {}", self.state)
        } else {
            format!("state: {}, not accepting work", self.state)
        }
    }
}

/// The owner of `home`'s profile store that listens where `bind` was attempted.
///
/// Candidates are the selected home, its registry root and its sibling
/// profiles: a second profile (or a standalone service beside a shared host) is
/// the case an operator needs to tell apart from an unrelated process.
pub(crate) async fn address_holder(home: &Path, bind: SocketAddr) -> Option<AddressHolder> {
    for candidate in candidates(home) {
        let Some(owner) = probe(&candidate).await else {
            continue;
        };
        if owner.listen.port() != bind.port()
            || !addresses_overlap(owner.listen.ip(), bind.ip())
        {
            continue;
        }
        return Some(AddressHolder {
            profile: mercury_library::profiles::name_for_home(&candidate).to_owned(),
            origin: owner.origin,
            state: owner.state,
            accepting_work: owner.accepting_work,
            shared: owner.shared,
        });
    }
    None
}

/// The startup error for a failed bind, preserving the OS error as the cause.
pub(crate) fn bind_error(
    bind: SocketAddr,
    error: std::io::Error,
    holder: Option<&AddressHolder>,
) -> anyhow::Error {
    let message = match holder {
        Some(holder) if holder.shared => format!(
            "Could not bind gateway to {bind}: the address is held by the shared gateway host that serves this installation's Mercury profile '{}' ({}, listening at {}). Stopping or draining that profile keeps the host's listener: stop the `gateway host` process, or choose another --port",
            holder.profile,
            holder.readiness(),
            holder.origin,
        ),
        Some(holder) => format!(
            "Could not bind gateway to {bind}: the address is already held by this installation's Mercury gateway for profile '{}' ({}, listening at {}). Stop or drain that owner, or choose another --port",
            holder.profile,
            holder.readiness(),
            holder.origin,
        ),
        None if error.kind() == std::io::ErrorKind::AddrInUse => format!(
            "Could not bind gateway to {bind}: the address is occupied by another process. Stop that process or choose another --port"
        ),
        None => format!("Could not bind gateway to {bind}"),
    };
    anyhow::Error::new(error).context(message)
}

/// The selected home, the profile store it belongs to and the named profiles in
/// that store, in a stable order so a slow probe cannot change which owner is
/// reported first.
///
/// A named profile's home is `<root>/profiles/<name>`. The default profile's
/// home is the store root itself, so its named profiles live below it: a
/// standalone default owner and a named owner share one store and can take each
/// other's port.
fn candidates(home: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![home.to_path_buf()];
    if let Some(store) = home
        .parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
    {
        if let Some(root) = store.parent() {
            candidates.push(root.to_path_buf());
        }
        named_profiles(&mut candidates, store);
    }
    named_profiles(&mut candidates, &home.join("profiles"));
    candidates.sort();
    candidates.dedup();
    candidates.truncate(MAX_CANDIDATES);
    candidates
}

/// Every directory in `store`, the shape of a named profile home. A missing or
/// unreadable store contributes nothing.
fn named_profiles(candidates: &mut Vec<PathBuf>, store: &Path) {
    candidates.extend(
        fs::read_dir(store)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir()),
    );
}

/// One private owner's own answer about its profile and listener.
struct Identity {
    origin: String,
    listen: SocketAddr,
    shared: bool,
    state: String,
    accepting_work: bool,
}

/// This home's own owner identity, or nothing when the socket is absent, does
/// not name this home, or is not a Mercury owner.
async fn probe(home: &Path) -> Option<Identity> {
    let expected = profile_id(home).ok()?;
    let reply = timeout(
        PROBE_TIMEOUT,
        query(
            home,
            "resolve-profile",
            serde_json::json!({ "home": expected }),
        ),
    )
    .await
    .ok()?
    .ok()??;
    let endpoint = &reply["endpoint"];
    if !super::native_endpoint(endpoint)
        || !super::same_profile(endpoint["profile_id"].as_str()?, &expected)
    {
        return None;
    }
    Some(Identity {
        origin: endpoint["api_origin"].as_str()?.to_owned(),
        listen: listen_address(endpoint)?,
        // A mounted profile answers on its own socket but is served by the
        // shared host's listener.
        shared: endpoint["multiplex"] == true,
        state: reply["state"]
            .as_str()
            .filter(|state| matches!(*state, "ready" | "degraded" | "draining"))?
            .to_owned(),
        accepting_work: reply["accepting_work"] == true,
    })
}

/// The listener address an owner advertises as its `api_origin`.
fn listener_of(origin: &str) -> Option<SocketAddr> {
    origin.split_once("://")?.1.parse().ok()
}

/// The listener address an owner reports, or the origin it advertises when the
/// reply predates the separate field. A reported address that does not parse is
/// no proof: falling back would compare a listener the owner did not name.
fn listen_address(endpoint: &Value) -> Option<SocketAddr> {
    match endpoint.get("listen_addr") {
        Some(reported) => reported.as_str()?.parse().ok(),
        None => listener_of(endpoint["api_origin"].as_str()?),
    }
}

/// Whether a listener on `held` takes the address a bind of `wanted` asks for,
/// proven in one address family: the same address, or a wildcard on either
/// side. Across families nothing is proven.
fn addresses_overlap(held: IpAddr, wanted: IpAddr) -> bool {
    match (held, wanted) {
        (IpAddr::V4(held), IpAddr::V4(wanted)) => {
            held.is_unspecified() || wanted.is_unspecified() || held == wanted
        }
        (IpAddr::V6(held), IpAddr::V6(wanted)) => {
            held.is_unspecified() || wanted.is_unspecified() || held == wanted
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Gateway, GatewayConfig, RunningGateway};
    use serde_json::{Value, json};
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    fn provider() -> mercury_engine::Config {
        mercury_engine::Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "bind-diagnostics".into(),
            api_key: String::new(),
            ..Default::default()
        }
    }

    /// A profile store root beside two named profiles.
    fn profile_store(root: &Path) -> (PathBuf, PathBuf) {
        let store = root.join("profiles");
        let first = store.join("first");
        let second = store.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        (first, second)
    }

    /// Start a profile gateway and publish the control socket the CLI would serve.
    async fn owner_on(home: &Path) -> (RunningGateway, CancellationToken, JoinHandle<()>) {
        let gateway = Gateway::start(GatewayConfig::new(home, provider()))
            .await
            .unwrap();
        let listener = super::super::transport::Listener::bind(home).unwrap();
        let stop = CancellationToken::new();
        let shared = gateway.shared.clone();
        let serving = home.to_path_buf();
        let control_stop = stop.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = control_stop.cancelled() => {}
                result = super::super::serve_control(listener, &serving, shared, control_stop.clone()) => {
                    result.unwrap()
                }
            }
        });
        (gateway, stop, task)
    }

    async fn stop_owner(gateway: RunningGateway, stop: CancellationToken, task: JoinHandle<()>) {
        stop.cancel();
        task.await.unwrap();
        gateway.shutdown().await.unwrap();
    }

    /// A dashboard basic-auth password, the credential a non-loopback bind needs.
    /// Nothing serves it here; it only admits the configuration `--host 0.0.0.0`
    /// starts with.
    fn remote_credential(home: &Path) {
        fs::write(
            home.join("config.yaml"),
            r#"dashboard:
  basic_auth:
    username: fixture
    password: fixture password
"#,
        )
        .unwrap();
    }

    /// A profile owner whose listener is `bound`, publishing the control socket
    /// the CLI serves. A wildcard `bound` is what `--host 0.0.0.0` takes, and a
    /// non-empty `mount` is what the shared host assigns.
    async fn owner_listening_on(
        home: &Path,
        bound: SocketAddr,
        mount: &str,
    ) -> (RunningGateway, CancellationToken, JoinHandle<()>) {
        let lock = super::super::try_profile_lock(home).unwrap().unwrap();
        let (gateway, _router) = crate::Gateway::build_profile(
            GatewayConfig::new(home, provider()),
            profile_id(home).unwrap(),
            mercury_library::profiles::name_for_home(home).to_owned(),
            lock,
            bound,
            mount.to_owned(),
        )
        .await
        .unwrap();
        // The router holds a Shared clone, which keeps the profile lock and would
        // stall shutdown; this fixture only serves the control socket.
        drop(_router);
        let listener = super::super::transport::Listener::bind(home).unwrap();
        let stop = CancellationToken::new();
        let shared = gateway.shared.clone();
        let serving = home.to_path_buf();
        let control_stop = stop.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = control_stop.cancelled() => {}
                result = super::super::serve_control(listener, &serving, shared, control_stop.clone()) => {
                    result.unwrap()
                }
            }
        });
        (gateway, stop, task)
    }

    /// Answer one `resolve-profile` request with a crafted control result.
    fn answer_once(home: &Path, reply: Value) -> JoinHandle<()> {
        let mut listener = super::super::transport::Listener::bind(home).unwrap();
        tokio::spawn(async move {
            let mut stream = listener.accept().await.unwrap();
            let request = super::super::read_line(&mut stream, 64 * 1024).await.unwrap();
            super::super::send_line(
                &mut stream,
                &json!({"protocol":1,"id":request["id"],"ok":true,"result":reply}),
            )
            .await
            .unwrap();
        })
    }

    /// Accept control connections and never answer them.
    fn answer_never(home: &Path) -> JoinHandle<()> {
        let mut listener = super::super::transport::Listener::bind(home).unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                held.push(listener.accept().await.unwrap());
            }
        })
    }

    fn resolved(home: &Path, origin: &str, state: &str) -> Value {
        json!({
            "resolve_protocol": 1, "state": state, "accepting_work": state != "draining",
            "attachable": true, "update_fenced": false,
            "endpoint": {"profile_id": profile_id(home).unwrap(), "implementation": "mercury",
                "api_origin": origin},
        })
    }

    fn address(origin: &str) -> SocketAddr {
        listener_of(origin).unwrap()
    }

    #[tokio::test]
    async fn a_ready_owner_is_named_for_the_address_it_listens_on() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let (gateway, stop, task) = owner_on(&first).await;

        let holder = address_holder(&second, gateway.address())
            .await
            .expect("a sibling owner listens on the attempted address");
        assert_eq!(holder.profile, "first");
        assert_eq!(holder.state, "ready");
        assert!(holder.accepting_work);
        assert_eq!(holder.origin, gateway.http_url());

        stop_owner(gateway, stop, task).await;
    }

    #[tokio::test]
    async fn a_draining_owner_reports_its_state_and_refuses_new_work() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let (gateway, stop, task) = owner_on(&first).await;
        // Hold an admission so the drain waits instead of releasing the lock now.
        let admission = gateway.shared.admitted_operations.token();
        gateway.shared.start_drain(Duration::from_secs(10)).unwrap();

        let holder = address_holder(&second, gateway.address())
            .await
            .expect("the draining owner still listens on the attempted address");
        assert_eq!(holder.profile, "first");
        assert_eq!(holder.state, "draining");
        assert!(!holder.accepting_work, "a draining owner does not accept work");

        drop(admission);
        stop_owner(gateway, stop, task).await;
    }

    #[tokio::test]
    async fn an_unrelated_listener_is_not_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let held = listener.local_addr().unwrap();
        let (gateway, stop, task) = owner_on(&first).await;

        assert!(
            address_holder(&first, held).await.is_none(),
            "the owner listens on another port, not the held one"
        );
        assert!(
            address_holder(&second, held).await.is_none(),
            "an unrelated listener must not be attributed to a Mercury profile"
        );

        drop(listener);
        stop_owner(gateway, stop, task).await;
    }

    #[tokio::test]
    async fn a_matching_port_on_another_address_is_not_an_overlap() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let (gateway, stop, task) = owner_on(&first).await;

        let elsewhere = SocketAddr::from(([127, 0, 0, 2], gateway.address().port()));
        assert!(
            address_holder(&second, elsewhere).await.is_none(),
            "the port matches but the address does not, so nothing overlaps"
        );

        stop_owner(gateway, stop, task).await;
    }

    #[tokio::test]
    async fn a_foreign_gateway_does_not_prove_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (_, second) = profile_store(directory.path());
        let origin = "http://127.0.0.1:8765";
        let mut reply = resolved(&second, origin, "ready");
        reply["endpoint"]["implementation"] = json!("hermes-python");
        let responder = answer_once(&second, reply);

        assert!(
            address_holder(&second, address(origin)).await.is_none(),
            "a stock gateway is not this installation's Mercury owner"
        );
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn a_control_endpoint_for_another_home_does_not_prove_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let origin = "http://127.0.0.1:8766";
        let responder = answer_once(&second, resolved(&first, origin, "ready"));

        assert!(
            address_holder(&second, address(origin)).await.is_none(),
            "an identity that names another home is not proof"
        );
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn an_unknown_readiness_state_does_not_prove_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (_, second) = profile_store(directory.path());
        let origin = "http://127.0.0.1:8767";
        let responder = answer_once(&second, resolved(&second, origin, "starting"));

        assert!(
            address_holder(&second, address(origin)).await.is_none(),
            "only a reported readiness state is shown to the operator"
        );
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn a_control_endpoint_that_never_answers_does_not_delay_diagnostics() {
        let directory = tempfile::tempdir().unwrap();
        let (_, second) = profile_store(directory.path());
        let silent = answer_never(&second);
        let asked = tokio::time::timeout(
            PROBE_TIMEOUT * 4,
            address_holder(&second, "127.0.0.1:8768".parse().unwrap()),
        )
        .await;
        assert!(matches!(asked, Ok(None)), "a silent endpoint is no owner");
        silent.abort();
    }

    #[test]
    fn candidates_cover_the_store_and_stay_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let root = directory.path().to_path_buf();
        assert_eq!(
            candidates(&second),
            vec![root.clone(), first.clone(), second.clone()],
            "the home, its registry root and its siblings, in a stable order"
        );
        assert_eq!(
            candidates(&root),
            vec![root.clone(), first.clone(), second.clone()],
            "the default profile's own home searches the store's named profiles too"
        );
        fs::write(root.join("profiles").join("notes.txt"), "not a profile").unwrap();
        assert!(
            !candidates(&second).contains(&root.join("profiles").join("notes.txt")),
            "a file in the store is not a profile home"
        );
        for index in 0..40 {
            fs::create_dir_all(root.join("profiles").join(format!("profile-{index:02}"))).unwrap();
        }
        assert_eq!(
            candidates(&second).len(),
            MAX_CANDIDATES,
            "a damaged store cannot turn the diagnostic into a directory walk"
        );
    }

    #[test]
    fn overlap_is_proven_in_one_address_family_only() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(addresses_overlap(loopback, loopback));
        assert!(addresses_overlap("0.0.0.0".parse().unwrap(), loopback));
        assert!(addresses_overlap(loopback, "0.0.0.0".parse().unwrap()));
        assert!(!addresses_overlap("127.0.0.2".parse().unwrap(), loopback));
        assert!(
            !addresses_overlap("::1".parse().unwrap(), loopback),
            "across families nothing is proven"
        );
        assert!(addresses_overlap("::1".parse().unwrap(), "::1".parse().unwrap()));
    }

    #[test]
    fn an_owner_origin_is_read_as_a_listener_address() {
        assert_eq!(
            listener_of("http://127.0.0.1:8765"),
            Some("127.0.0.1:8765".parse().unwrap())
        );
        assert_eq!(
            listener_of("https://[::1]:8765"),
            Some("[::1]:8765".parse().unwrap())
        );
        assert_eq!(listener_of("127.0.0.1:8765"), None, "an origin needs a scheme");
        assert_eq!(listener_of("http://localhost"), None);
    }

    #[tokio::test]
    async fn a_wildcard_owner_is_named_for_another_loopback_address() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        remote_credential(&first);
        // What `--host 0.0.0.0` binds: one socket taking every address of the
        // family, while the owner advertises the loopback origin clients dial.
        let wildcard = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let bound = wildcard.local_addr().unwrap();
        let (gateway, stop, task) = owner_listening_on(&first, bound, "").await;

        let elsewhere = SocketAddr::from(([127, 0, 0, 2], bound.port()));
        let holder = address_holder(&second, elsewhere)
            .await
            .expect("the wildcard listener takes every loopback address on its port");
        assert_eq!(holder.profile, "first");
        assert_eq!(
            holder.origin,
            gateway.http_url(),
            "the origin clients dial stays the advertised loopback"
        );
        assert!(!holder.shared, "a profile's own listener is not a shared host");

        stop_owner(gateway, stop, task).await;
        drop(wildcard);
    }

    #[tokio::test]
    async fn a_mounted_profile_names_the_shared_host_that_keeps_the_listener() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = profile_store(directory.path());
        let host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bound = host.local_addr().unwrap();
        let (gateway, stop, task) = owner_listening_on(
            &first,
            bound,
            "/__hermes/profile/0123456789abcdef0123456789abcdef",
        )
        .await;

        let holder = address_holder(&second, bound)
            .await
            .expect("a shared host's listener is published by every mounted profile");
        assert_eq!(holder.profile, "first");
        assert!(holder.shared, "a mounted profile listens through the shared host");

        let text = format!(
            "{:#}",
            bind_error(
                bound,
                std::io::Error::new(std::io::ErrorKind::AddrInUse, "held"),
                Some(&holder)
            )
        );
        assert!(text.contains("shared gateway host"), "{text}");
        assert!(text.contains("profile 'first'"), "{text}");
        assert!(
            text.contains("stop the `gateway host` process"),
            "the operator is told what releases a listener a drain keeps: {text}"
        );
        assert!(
            !text.contains("Stop or drain that owner"),
            "draining a mounted profile cannot release the host's listener: {text}"
        );

        stop_owner(gateway, stop, task).await;
        drop(host);
    }

    #[tokio::test]
    async fn an_owner_without_a_bound_address_is_matched_on_its_origin() {
        let directory = tempfile::tempdir().unwrap();
        let (_, second) = profile_store(directory.path());
        let origin = "http://127.0.0.1:8769";
        let responder = answer_once(&second, resolved(&second, origin, "ready"));

        let holder = address_holder(&second, address(origin))
            .await
            .expect("a reply that only advertises an origin still proves its listener");
        assert_eq!(holder.origin, origin);
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn a_malformed_bound_address_does_not_prove_an_owner() {
        let directory = tempfile::tempdir().unwrap();
        let (_, second) = profile_store(directory.path());
        let origin = "http://127.0.0.1:8770";
        let mut reply = resolved(&second, origin, "ready");
        reply["endpoint"]["listen_addr"] = json!("not-an-address");
        let responder = answer_once(&second, reply);

        assert!(
            address_holder(&second, address(origin)).await.is_none(),
            "an unreadable listen address must not fall back to the advertised origin"
        );
        responder.await.unwrap();
    }

    #[test]
    fn a_bind_failure_names_the_address_the_owner_and_the_os_error() {
        let holder = AddressHolder {
            profile: "first".into(),
            origin: "http://127.0.0.1:8765".into(),
            state: "ready".into(),
            accepting_work: true,
            shared: false,
        };
        let error = bind_error(
            "127.0.0.1:8765".parse().unwrap(),
            std::io::Error::new(std::io::ErrorKind::AddrInUse, "the fixture socket is in use"),
            Some(&holder),
        );
        let text = format!("{error:#}");
        assert!(text.contains("127.0.0.1:8765"), "the attempted address is named");
        assert!(text.contains("profile 'first'"), "the owning profile is named");
        assert!(text.contains("state: ready"), "the readiness state is named");
        assert!(
            text.contains("the fixture socket is in use"),
            "the OS error stays the cause"
        );

        let draining = AddressHolder {
            state: "draining".into(),
            accepting_work: false,
            ..holder
        };
        let text = format!(
            "{:#}",
            bind_error(
                "127.0.0.1:8765".parse().unwrap(),
                std::io::Error::new(std::io::ErrorKind::AddrInUse, "held"),
                Some(&draining)
            )
        );
        assert!(text.contains("state: draining, not accepting work"), "{text}");
    }

    #[test]
    fn an_occupied_address_without_an_owner_stays_a_port_collision() {
        let error = bind_error(
            "127.0.0.1:8765".parse().unwrap(),
            std::io::Error::new(std::io::ErrorKind::AddrInUse, "occupied"),
            None,
        );
        let text = format!("{error:#}");
        assert!(text.contains("127.0.0.1:8765"));
        assert!(text.contains("occupied by another process"));
        assert!(!text.contains("Mercury gateway"), "no owner is claimed");
    }

    #[test]
    fn other_bind_failures_are_not_reported_as_a_collision() {
        let error = bind_error(
            "127.0.0.1:80".parse().unwrap(),
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied"),
            None,
        );
        let text = format!("{error:#}");
        assert!(text.contains("127.0.0.1:80"));
        assert!(!text.contains("occupied"));
        assert!(text.contains("permission denied"));
    }
}
