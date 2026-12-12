//! Launch-stamped, receiver-compatible reports from the standalone gateway owner.
pub(crate) mod payload;
mod schedule;
mod target;

use crate::Shared;
use schedule::Schedule;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, Weak},
    time::{Duration, SystemTime},
};
use target::Target;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const ENV: &str = "GATEWAY_STATUS_REPORT_URL";
static LAUNCH: OnceLock<Arc<Target>> = OnceLock::new();

/// Consume the launch stamp before plugins, profile configuration or child processes can see it.
///
/// # Safety
/// Call only at the start of binary main, before starting any other thread that may read the environment.
pub unsafe fn capture_report_environment(gateway_role: bool) {
    let Some(raw) = std::env::var_os(ENV) else {
        return;
    };
    // SAFETY: the binary entry points satisfy the single-threaded startup contract above.
    unsafe { std::env::remove_var(ENV) };
    if !gateway_role || raw.is_empty() {
        return;
    }
    if raw.to_str().is_some_and(|s| s.trim().is_empty()) {
        return;
    }
    if let Some(target) = raw.to_str().and_then(Target::parse) {
        let _ = LAUNCH.set(Arc::new(target));
    } else {
        eprintln!("Ignoring malformed GATEWAY_STATUS_REPORT_URL");
    }
}

pub(super) fn start(shared: &Arc<Shared>, root: &Path) {
    let Some(target) = LAUNCH.get() else { return };
    if mercury_library::profiles::name_for_home(root) != "default" {
        return;
    }
    let Some(leases) = lease_dir() else { return };
    let Ok(client) = target::client().build() else {
        return;
    };
    shared.gateway_tasks.spawn(run(
        Arc::downgrade(shared),
        target.clone(),
        leases,
        client,
        shared.admission_paused.clone(),
        shared.shutdown.clone(),
    ));
}

/// Use a per-account path. Linux login sessions and services can have different HOME and
/// XDG directories, so neither launch gets to choose its own election folder.
#[cfg(target_os = "linux")]
fn lease_dir() -> Option<PathBuf> {
    use std::{ffi::{CStr, OsStr}, os::unix::ffi::OsStrExt, ptr};

    // SAFETY: reading the process identity takes no arguments.
    let uid = unsafe { libc::geteuid() };
    let mut buffer = vec![0u8; 16 * 1024];
    loop {
        // SAFETY: passwd contains only integer and raw pointer fields, all valid when zeroed.
        let mut record: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result = ptr::null_mut();
        // SAFETY: the output record, result slot and buffer are valid for the call.
        let code = unsafe {
            libc::getpwuid_r(uid, &mut record, buffer.as_mut_ptr().cast(), buffer.len(), &mut result)
        };
        if code == libc::ERANGE && buffer.len() < 1024 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if code != 0 || !ptr::eq(result, &record) { return None; }
        let offset = record.pw_dir.addr().checked_sub(buffer.as_ptr().addr())?;
        let home = CStr::from_bytes_until_nul(buffer.get(offset..)?).ok()?;
        let home = Path::new(OsStr::from_bytes(home.to_bytes()));
        return home.is_absolute().then(|| home.join(".local/share/hermesrustdesktop/status-report-leases"));
    }
}

#[cfg(not(target_os = "linux"))]
fn lease_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("org", "HermesRust", "Hermes Rust Desktop")
        .map(|dirs| dirs.data_local_dir().join("status-report-leases"))
}

fn jitter() -> i16 {
    (Uuid::new_v4().as_u128() % 201) as i16 - 100
}

// A monotonic sleep can pause across a machine suspend. On wake recheck wall time
// within a second; a backwards clock correction does not lengthen the remaining delay.
async fn wait(mut remaining: Duration) {
    let mut last = SystemTime::now();
    while !remaining.is_zero() {
        tokio::time::sleep(remaining.min(Duration::from_secs(1))).await;
        let now = SystemTime::now();
        remaining = remaining.saturating_sub(now.duration_since(last).unwrap_or_default());
        last = now;
    }
}

async fn run(
    shared: Weak<Shared>,
    target: Arc<Target>,
    leases: PathBuf,
    client: reqwest::Client,
    draining: CancellationToken,
    stopping: CancellationToken,
) {
    let stop = async {
        tokio::select! { _ = draining.cancelled() => {}, _ = stopping.cancelled() => {} }
    };
    tokio::pin!(stop);
    let mut lease = None;
    let boot = Uuid::new_v4().simple().to_string();
    let mut seq = 0;
    let mut body = Vec::new();
    let mut schedule = Schedule::default();
    let mut delay = Duration::ZERO;
    loop {
        tokio::select! { biased; _ = &mut stop => break, _ = wait(delay) => {} }
        if lease.is_none() {
            let target = target.clone();
            let path = leases.clone();
            let acquire = tokio::task::spawn_blocking(move || target.try_lease(&path));
            lease = tokio::select! { biased; _ = &mut stop => break, result = acquire => result.ok().and_then(Result::ok) };
            if lease.is_none() {
                delay = Duration::from_secs(120);
                continue;
            }
        }
        if !schedule.retry {
            let Some(owner) = shared.upgrade() else {
                return;
            };
            seq += 1;
            body = payload::beat(owner.readiness_snapshot(), &boot, seq);
        }
        // Once the hold expires a drain may report, even if the next POST is still in flight.
        schedule.held = false;
        let post = target.post(&client, &body, Duration::from_secs(10));
        let reply = tokio::select! { biased; _ = &mut stop => break, result = post => result };
        delay = schedule.settle(reply, jitter());
    }
    // Upstream goodbye means the machine is about to suspend. A native orderly
    // drain is a lifecycle observation on a running host and uses a final beat.
    if lease.is_some() && !schedule.held {
        let final_body = shared
            .upgrade()
            .filter(|s| s.drain_deadline.get().is_some())
            .map(|owner| payload::beat(owner.readiness_snapshot(), &boot, seq + 1));
        if let Some(body) = final_body {
            target.post(&client, &body, Duration::from_secs(3)).await;
        }
    }
}

#[cfg(test)]
mod tests;
