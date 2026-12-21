//! One loopback HTTP listener with independently owned profile authorities.

use super::{Gateway, GatewayConfig, bind_listener, lock, new_id, owner, serve_listener};
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::{
    collections::HashMap,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::oneshot, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const MOUNT_ROOT: &str = "/__hermes/profile/";

pub(super) fn valid_mount(mount: &str) -> bool {
    mount.is_empty()
        || mount.strip_prefix(MOUNT_ROOT).is_some_and(|id| {
            id.len() == 32
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

fn home_key(id: &str) -> String {
    #[cfg(windows)]
    {
        id.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        id.to_owned()
    }
}

#[derive(Clone)]
struct Route {
    router: Router,
    shutdown: CancellationToken,
    profile: Served,
}

/// A profile this listener serves, as its private owner may read it.
#[derive(Clone)]
pub(super) struct Served {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) library: mercury_library::Library,
}

/// The profiles mounted beside one another, for reads that span the host.
/// It only reads: a profile's lock, tickets and sessions stay its own.
#[derive(Clone)]
pub(super) struct Directory(Arc<Mutex<Registry>>);

impl Directory {
    /// Published profiles that are not stopping, ordered by home.
    pub(super) fn served(&self) -> Vec<Served> {
        let registry = lock(&self.0);
        let mut profiles: Vec<&Entry> = registry.profiles.values().collect();
        profiles.sort_by(|left, right| left.home.cmp(&right.home));
        profiles
            .into_iter()
            .filter(|entry| !entry.stop.is_cancelled())
            .filter_map(|entry| entry.route.as_ref())
            .filter(|route| !route.shutdown.is_cancelled())
            .map(|route| route.profile.clone())
            .collect()
    }
}

struct Entry {
    /// Canonical profile home, kept so shutdown abandonment can name
    /// the profile instead of only its position in a list.
    home: PathBuf,
    mount: String,
    token: String,
    stop: CancellationToken,
    done: CancellationToken,
    route: Option<Route>,
}

#[derive(Default)]
struct Registry {
    closed: bool,
    profiles: HashMap<String, Entry>,
}

impl Registry {
    /// Cancel every profile and return each profile's home path with
    /// its done signal, sorted by home so indices are stable. The
    /// caller names unfinished profiles by home (plus index) instead
    /// of discarding the identity here.
    fn close(&mut self) -> Vec<(PathBuf, CancellationToken)> {
        self.closed = true;
        let mut profiles: Vec<&Entry> = self.profiles.values().collect();
        profiles.sort_by(|left, right| left.home.cmp(&right.home));
        profiles
            .into_iter()
            .map(|profile| {
                profile.stop.cancel();
                (profile.home.clone(), profile.done.clone())
            })
            .collect()
    }
}

/// A reservation persists through startup and drain, including lock release.
struct Registration {
    registry: Arc<Mutex<Registry>>,
    key: String,
    mount: String,
    stop: CancellationToken,
}

impl Registration {
    fn publish(&self, route: Route) -> Result<()> {
        let mut registry = lock(&self.registry);
        ensure!(!self.stop.is_cancelled(), "Profile startup was stopped");
        registry
            .profiles
            .get_mut(&self.key)
            .expect("profile reservation")
            .route = Some(route);
        Ok(())
    }

    fn unpublish(&self) {
        self.stop.cancel();
        lock(&self.registry)
            .profiles
            .get_mut(&self.key)
            .expect("profile reservation")
            .route = None;
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut registry = lock(&self.registry);
        if let Some(entry) = registry.profiles.remove(&self.key) {
            entry.done.cancel();
        }
    }
}

/// A loopback listener that serves separately locked profiles on distinct mounts.
pub struct GatewayHost {
    address: SocketAddr,
    registry: Arc<Mutex<Registry>>,
    stop: CancellationToken,
    task: Option<JoinHandle<Result<()>>>,
}

impl GatewayHost {
    pub async fn bind(bind: SocketAddr) -> Result<Self> {
        let listener = bind_listener(bind).await?;
        let address = listener.local_addr()?;
        let registry = Arc::new(Mutex::new(Registry::default()));
        let router = Router::new()
            .fallback(dispatch)
            .with_state(registry.clone());
        let stop = CancellationToken::new();
        let listener_stop = stop.clone();
        let listener_registry = registry.clone();
        let task = tokio::spawn(async move {
            let result = serve_listener(listener, router, listener_stop).await;
            let _ = lock(&listener_registry).close();
            result
        });
        Ok(Self {
            address,
            registry,
            stop,
            task: Some(task),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Start a test profile and return its HTTP mount and connected native client.
    #[cfg(feature = "test-support")]
    pub async fn start_test_profile(
        &self,
        config: GatewayConfig,
    ) -> Result<(String, crate::client::GatewayClient)> {
        let profile = self.start_profile(config).await?;
        let client = crate::client::GatewayClient::default();
        profile.connect(&client).await?;
        Ok((profile.api_base_url(), client))
    }

    /// Start a profile and publish its private owner endpoint.
    ///
    /// The host supplies the bound address for every profile. Each profile's
    /// configuration supplies its credentials, runtime, and storage.
    pub async fn start_profile(&self, mut config: GatewayConfig) -> Result<owner::OwnerConnection> {
        fs::create_dir_all(&config.library_root)?;
        config.library_root = fs::canonicalize(&config.library_root)?;
        let id = owner::profile_id(&config.library_root)?;
        if config.token.is_empty() {
            config.token = format!("{}{}", new_id(), new_id());
        }
        let key = home_key(&id);
        let settling = lock(&self.registry).profiles.get(&key)
            .filter(|profile| profile.stop.is_cancelled()).map(|profile| profile.done.clone());
        if let Some(settling) = settling {
            tokio::time::timeout(Duration::from_secs(8), settling.cancelled())
                .await.context("Previous hosted profile is still shutting down")?;
        }
        let mount = format!("{MOUNT_ROOT}{}", new_id());
        let stop = CancellationToken::new();
        let abandoned = stop.clone().drop_guard();
        {
            let mut registry = lock(&self.registry);
            ensure!(!registry.closed, "Gateway host is shutting down");
            ensure!(
                !registry.profiles.contains_key(&key),
                "Gateway host already manages this profile"
            );
            ensure!(
                registry
                    .profiles
                    .values()
                    .all(|profile| !super::same_secret(&profile.token, &config.token)),
                "Hosted profiles must use distinct gateway tokens"
            );
            ensure!(
                registry
                    .profiles
                    .values()
                    .all(|profile| profile.mount != mount),
                "Could not allocate a distinct profile mount"
            );
            registry.profiles.insert(
                key.clone(),
                Entry {
                    home: config.library_root.clone(),
                    mount: mount.clone(),
                    token: config.token.clone(),
                    stop: stop.clone(),
                    done: CancellationToken::new(),
                    route: None,
                },
            );
        }
        let registration = Registration {
            registry: self.registry.clone(),
            key,
            mount,
            stop,
        };
        let address = self.address;
        let (ready, outcome) = oneshot::channel();
        tokio::spawn(async move {
            let mut ready = Some(ready);
            let result = run_profile(&registration, config, id, address, &mut ready).await;
            drop(registration);
            if let Some(ready) = ready {
                let _ = ready
                    .send(result.and_then(|()| anyhow::bail!("Profile exited during startup")));
            } else if let Err(error) = result {
                eprintln!("Hosted profile stopped: {error:#}");
            }
        });
        let result = outcome
            .await
            .context("Profile startup task stopped unexpectedly")?;
        if result.is_ok() {
            abandoned.disarm();
        }
        result
    }

    /// Drain the authority owning the canonical home and wait for its lock.
    pub async fn stop_profile(&self, home: &Path) -> Result<bool> {
        let canonical = match fs::canonicalize(home) {
            Ok(canonical) => canonical,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let key = home_key(&owner::profile_id(&canonical)?);
        let done = {
            let registry = lock(&self.registry);
            let Some(entry) = registry.profiles.get(&key) else {
                return Ok(false);
            };
            entry.stop.cancel();
            entry.done.clone()
        };
        done.cancelled().await;
        Ok(true)
    }

    pub async fn shutdown(mut self) -> Result<()> {
        let draining = lock(&self.registry).close();
        self.stop.cancel();
        // Every profile's stop was cancelled together, so their shutdowns
        // run concurrently; wait on all done signals under one bound
        // instead of one bound per profile. The bound must exceed a
        // single profile's worst case: its shutdown phases run
        // sequentially (listener, services with nested bounded phases,
        // profile release), each bounded at 5s, so a slow-but-healthy
        // profile can legitimately need ~20s. 25s covers that; a profile
        // still unfinished after it is stuck, and abandoning it is an
        // error, never a silent success.
        const PROFILE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(25);
        let items: Vec<(String, super::shutdown_bound::ShutdownFuture)> = draining
            .into_iter()
            .enumerate()
            .map(|(index, (home, done))| {
                (
                    format!("{}[{index}]", home.display()),
                    Box::pin(async move {
                        done.cancelled().await;
                    }) as super::shutdown_bound::ShutdownFuture,
                )
            })
            .collect();
        let unfinished = super::shutdown_bound::await_shutdown_group(
            "hosted_profile",
            PROFILE_SHUTDOWN_TIMEOUT,
            items,
        )
        .await;
        let listener_result = match self.task.take() {
            Some(mut task) => {
                match super::shutdown_bound::await_shutdown_task(
                    "host_listener",
                    "Gateway host listener task stopped unexpectedly",
                    &mut task,
                )
                .await
                {
                    Ok(Some(result)) => result,
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                }
            }
            None => Ok(()),
        };
        listener_result?;
        ensure!(
            unfinished.is_empty(),
            "{} hosted profile(s) did not finish shutting down within {PROFILE_SHUTDOWN_TIMEOUT:?}: {}",
            unfinished.len(),
            unfinished.join(", ")
        );
        Ok(())
    }
}

impl Drop for GatewayHost {
    fn drop(&mut self) {
        let _ = lock(&self.registry).close();
        self.stop.cancel();
    }
}

async fn run_profile(
    registration: &Registration,
    config: GatewayConfig,
    id: String,
    address: SocketAddr,
    ready: &mut Option<oneshot::Sender<Result<owner::OwnerConnection>>>,
) -> Result<()> {
    let home = config.library_root.clone();
    ensure!(
        !registration.stop.is_cancelled(),
        "Profile startup was stopped"
    );
    let owner_lock =
        owner::try_profile_lock(&home)?.context("An owner is running for this profile")?;
    ensure!(
        owner::discover(&home).await?.is_none(),
        "An owner is running for this profile"
    );
    ensure!(
        !registration.stop.is_cancelled(),
        "Profile startup was stopped"
    );
    let name = mercury_library::profiles::name_for_home(&home).to_owned();
    let (runtime, router) = Gateway::build_profile(
        config,
        id,
        name,
        owner_lock,
        address,
        registration.mount.clone(),
    )
    .await?;
    let shutdown = runtime.shared.shutdown.clone();
    let _ = runtime.shared.host.set(Directory(registration.registry.clone()));
    let profile = Served {
        id: runtime.shared.profile_id.clone(),
        name: runtime.shared.profile_name.clone(),
        library: runtime.shared.library.clone(),
    };
    let serving = async {
        let control = owner::hosted_control(home.clone(), runtime.shared.clone())?;
        let serve_profile = async {
            registration.publish(Route {
                router,
                shutdown: shutdown.clone(),
                profile,
            })?;
            let connection = owner::discover(&home)
                .await?
                .context("Profile owner did not publish an endpoint")?;
            ensure!(
                !registration.stop.is_cancelled(),
                "Profile startup was stopped"
            );
            let _ = ready.take().expect("startup result").send(Ok(connection));
            tokio::select! {
                _ = registration.stop.cancelled() => Ok(()),
                _ = shutdown.cancelled() => Ok(()),
            }
        };
        tokio::select! {
            result = serve_profile => result,
            result = control => result,
        }
    }
    .await;
    runtime.shared.stop_now();
    registration.unpublish();
    let drained = runtime.shutdown().await;
    serving.and(drained)
}

async fn dispatch(State(registry): State<Arc<Mutex<Registry>>>, mut request: Request) -> Response {
    let Some(profile_path) = request.uri().path().strip_prefix(MOUNT_ROOT) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some((selector, suffix)) = profile_path.split_once('/') else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mount = &request.uri().path()[..MOUNT_ROOT.len() + selector.len()];
    if !valid_mount(mount) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let route = {
        let registry = lock(&registry);
        registry
            .profiles
            .values()
            .find(|entry| entry.mount == mount && !entry.stop.is_cancelled())
            .and_then(|entry| entry.route.clone().map(|route| (route, entry.stop.clone())))
    };
    let Some((route, stop)) = route else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut path = format!("/{suffix}");
    if let Some(query) = request.uri().query() {
        path.push('?');
        path.push_str(query);
    }
    let Ok(path) = path.parse() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let mut uri = request.uri().clone().into_parts();
    uri.path_and_query = Some(path);
    let Ok(uri) = axum::http::Uri::from_parts(uri) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    *request.uri_mut() = uri;
    tokio::select! {
        biased;
        _ = stop.cancelled() => StatusCode::NOT_FOUND.into_response(),
        _ = route.shutdown.cancelled() => StatusCode::NOT_FOUND.into_response(),
        result = route.router.oneshot(request) => match result {
            Ok(response) => response,
            Err(never) => match never {},
        },
    }
}
