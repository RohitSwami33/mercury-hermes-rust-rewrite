//! The profile owner's deterministic curation deadline and foreground activity fence.
use super::{Shared, lock};
use anyhow::Result;
use mercury_engine::managed_skills::Store;
use std::{
    future::pending,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Notify, time::Instant};

const BUSY_RETRY: Duration = Duration::from_secs(2);
const ERROR_RETRY: Duration = Duration::from_secs(30);
const MAX_CLOCK_STEP: Duration = Duration::from_secs(60);

pub(super) struct SkillCurator {
    state: Mutex<Activity>,
    changed: Notify,
}

struct Activity {
    last_activity: Instant,
    in_flight: usize,
}

pub(super) struct Foreground<'a>(&'a SkillCurator);

impl SkillCurator {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(Activity {
                last_activity: Instant::now(),
                in_flight: 0,
            }),
            changed: Notify::new(),
        }
    }

    pub(super) fn note_activity(&self) {
        lock(&self.state).last_activity = Instant::now();
        self.wake();
    }

    pub(super) fn wake(&self) {
        self.changed.notify_one();
    }

    fn begin(&self) -> Foreground<'_> {
        let mut activity = lock(&self.state);
        activity.in_flight += 1;
        activity.last_activity = Instant::now();
        self.wake();
        Foreground(self)
    }

    fn elapsed_idle(&self) -> Option<Duration> {
        let activity = lock(&self.state);
        (activity.in_flight == 0).then(|| activity.last_activity.elapsed())
    }

    async fn wait(&self, owner: &Shared, delay: Option<Duration>) {
        tokio::select! {
            _ = owner.shutdown.cancelled() => {},
            _ = self.changed.notified() => {},
            _ = async { match delay {
                Some(delay) => tokio::time::sleep(delay).await,
                None => pending::<()>().await,
            } } => {},
        }
    }
}

impl Drop for Foreground<'_> {
    fn drop(&mut self) {
        let mut activity = lock(&self.0.state);
        activity.in_flight -= 1;
        activity.last_activity = Instant::now();
        self.0.wake();
    }
}

impl Shared {
    pub(super) fn skill_foreground(&self) -> Foreground<'_> {
        let _admissions = lock(&self.admissions);
        self.skill_curator.begin()
    }

    fn try_skill_curation(&self, store: &Store) -> Result<bool> {
        // Admission and claim keep this lock until their durable receipt is visible.
        let Ok(_admissions) = self.admissions.try_lock() else {
            return Ok(false);
        };
        if self.shutdown.is_cancelled() {
            return Ok(false);
        }
        let Ok(sessions) = self.sessions.try_lock() else {
            return Ok(false);
        };
        if sessions.values().any(|session| {
            session.view.try_lock().map_or(true, |view| {
                view.running
                    || view
                        .authority
                        .receipts
                        .iter()
                        .any(|receipt| receipt.status != "terminal")
            })
        }) {
            return Ok(false);
        }
        drop(sessions);
        // Settlement updates activity before clearing the running flag.
        let Some(elapsed_idle) = self.skill_curator.elapsed_idle() else {
            return Ok(false);
        };
        store.curate_if_idle(now_ms(), elapsed_idle.as_secs())?;
        Ok(true)
    }
}

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub(super) async fn run(owner: Arc<Shared>) {
    let store = Store::new(owner.library.root());
    let curator = &owner.skill_curator;
    while !owner.shutdown.is_cancelled() {
        let read = store.clone();
        let status = match tokio::task::spawn_blocking(move || read.curator_status(now_ms())).await
        {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                eprintln!("Could not read skill curator status: {error:#}");
                curator.wait(&owner, Some(ERROR_RETRY)).await;
                continue;
            }
            Err(error) => {
                eprintln!("Skill curator status task stopped: {error}");
                break;
            }
        };
        if status.paused {
            curator.wait(&owner, None).await;
            continue;
        }
        let deadline =
            Duration::from_millis(status.next_run_ms.saturating_sub(now_ms()).max(0) as u64);
        let idle = match curator.elapsed_idle() {
            Some(elapsed) => {
                Duration::from_secs(status.policy.idle_seconds).saturating_sub(elapsed)
            }
            None => BUSY_RETRY,
        };
        let wait = deadline.max(idle).min(MAX_CLOCK_STEP);
        if !wait.is_zero() {
            curator.wait(&owner, Some(wait)).await;
            continue;
        }
        let worker = owner.clone();
        let target = store.clone();
        match tokio::task::spawn_blocking(move || worker.try_skill_curation(&target)).await {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => curator.wait(&owner, Some(BUSY_RETRY)).await,
            Ok(Err(error)) => {
                eprintln!("Skill curation deferred: {error:#}");
                curator.wait(&owner, Some(ERROR_RETRY)).await;
            }
            Err(error) => {
                eprintln!("Skill curation task stopped: {error}");
                break;
            }
        }
    }
}
