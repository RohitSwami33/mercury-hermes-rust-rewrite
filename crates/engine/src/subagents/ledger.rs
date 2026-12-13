use super::Progress;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn unfinished(status: &str) -> bool {
    matches!(status, "queued" | "running" | "cancelling")
}

#[derive(Clone)]
pub struct DelegationControls(Arc<Ledger>);

struct Ledger {
    path: PathBuf,
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    records: BTreeMap<String, Progress>,
    cancellations: BTreeMap<String, CancellationToken>,
    running: BTreeSet<String>,
    closed: bool,
    /// The spawn-pause flag and its wakeup, held behind an `Arc` so a
    /// child ledger can adopt its parent's handle instead of copying
    /// the value once at child start (see `adopt_paused_from`).
    /// Loads and stores through one ledger are serialized by that
    /// ledger's lock, but an ancestor's store goes through the
    /// ancestor's lock, so it can land between this ledger's
    /// `enqueue` check and insert. `start` rechecks the flag after
    /// persisting and narrows the remaining window to the span
    /// between that recheck and the insert, with no await or file
    /// IO in between.
    paused: Arc<(AtomicBool, Notify)>,
}

impl DelegationControls {
    pub(crate) fn open(conversation: &Path) -> Result<Self> {
        let path = conversation.join("delegations.json");
        let mut records: BTreeMap<String, Progress> = match fs::File::open(&path) {
            Ok(file) => {
                serde_json::from_reader(file).context("Invalid conversation delegations")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error).context("Could not read conversation delegations"),
        };
        let mut recovered = false;
        for progress in records
            .values_mut()
            .filter(|progress| unfinished(&progress.status))
        {
            progress.status = "interrupted".into();
            progress.summary =
                Some("The conversation owner ended before the child settled.".into());
            progress.current_tool = None;
            progress.updated_at = super::now();
            recovered = true;
        }
        if recovered {
            persist(&path, &records)?;
        }
        Ok(Self(Arc::new(Ledger {
            path,
            state: Mutex::new(State {
                records,
                ..State::default()
            }),
            changed: Notify::new(),
        })))
    }

    pub fn list(&self, id: Option<&str>) -> Vec<Progress> {
        let mut result: Vec<_> = self
            .0
            .state
            .lock()
            .unwrap()
            .records
            .values()
            .filter(|row| id.is_none_or(|id| row.id == id || row.delegation_id == id))
            .cloned()
            .collect();
        result.sort_by(|left, right| {
            (left.started_at, &left.delegation_id, left.task_index).cmp(&(
                right.started_at,
                &right.delegation_id,
                right.task_index,
            ))
        });
        result
    }

    pub fn has_running_jobs(&self) -> bool {
        !self.0.state.lock().unwrap().cancellations.is_empty()
    }

    /// Whether new spawns are paused. Running children are unaffected.
    pub fn is_paused(&self) -> bool {
        self.0.state.lock().unwrap().paused.0.load(Ordering::SeqCst)
    }

    /// Pause or unpause new spawns, returning the new state. Children that
    /// already started keep running; queued children fail to start while
    /// paused instead of running. A queued child waiting for a
    /// concurrency slot is woken through the shared handle and settles
    /// promptly instead of waiting for the slot to free.
    pub fn set_paused(&self, paused: bool) -> bool {
        let handle = {
            let state = self.0.state.lock().unwrap();
            state.paused.0.store(paused, Ordering::SeqCst);
            state.paused.clone()
        };
        handle.1.notify_waiters();
        self.0.changed.notify_waiters();
        paused
    }

    /// Adopt another ledger's pause flag, replacing this ledger's handle
    /// with a clone of `other`'s. Records, the on-disk ledger and the
    /// change notification stay per-ledger; only the flag and its wakeup
    /// are shared, so a pause set on an ancestor after this ledger's
    /// owner started is seen by this ledger's `enqueue`/`start` checks
    /// (and, transitively, by ledgers that adopt from it). Children
    /// already running keep running. A queued child waiting for a
    /// concurrency slot is woken through the shared handle when the
    /// pause lands and settles as interrupted instead of starting; an
    /// unpause wakeup makes it recheck and keep waiting for the slot.
    pub(crate) fn adopt_paused_from(&self, other: &DelegationControls) {
        let shared = other.0.state.lock().unwrap().paused.clone();
        let previous = {
            let mut state = self.0.state.lock().unwrap();
            let previous = state.paused.clone();
            state.paused = shared.clone();
            previous
        };
        // Wake waiters parked on the previous handle so they loop,
        // see the adoption, and re-register on the adopted handle;
        // also notify the adopted handle for waiters that enabled on
        // it after the swap. At child open (before execute) no
        // waiters exist on this ledger yet, so this is a no-op there.
        previous.1.notify_waiters();
        shared.1.notify_waiters();
    }

    pub fn cancel(&self, id: Option<&str>) -> Result<usize> {
        let mut state = self.0.state.lock().unwrap();
        let mut updated = state.records.clone();
        let ids: Vec<_> = updated
            .values_mut()
            .filter(|row| {
                id.is_none_or(|id| row.id == id || row.delegation_id == id)
                    && matches!(row.status.as_str(), "queued" | "running")
            })
            .map(|row| {
                row.status = "cancelling".into();
                row.updated_at = super::now();
                row.id.clone()
            })
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        persist(&self.0.path, &updated)?;
        state.records = updated;
        for id in &ids {
            if let Some(cancel) = state.cancellations.get(id) {
                cancel.cancel();
            }
        }
        self.0.changed.notify_waiters();
        Ok(ids.len())
    }

    pub async fn wait_idle(&self) {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.has_running_jobs() {
                return;
            }
            changed.await;
        }
    }

    pub fn interrupt_all(&self) {
        self.0.state.lock().unwrap().closed = true;
        if let Err(error) = self.cancel(None) {
            eprintln!("Could not record delegation cancellation: {error:#}");
            for token in self.0.state.lock().unwrap().cancellations.values() {
                token.cancel();
            }
        }
    }

    pub(super) fn enqueue(
        &self,
        batch: &[Progress],
        parent: &CancellationToken,
    ) -> Result<Vec<CancellationToken>> {
        let mut state = self.0.state.lock().unwrap();
        ensure!(!state.closed, "The conversation owner is stopping");
        ensure!(
            !state.paused.0.load(Ordering::SeqCst),
            "Delegation spawning is paused; clear the pause before spawning new children"
        );
        let mut updated = state.records.clone();
        for row in batch {
            ensure!(
                updated.insert(row.id.clone(), row.clone()).is_none(),
                "Duplicate delegation task ID"
            );
        }
        persist(&self.0.path, &updated)?;
        state.records = updated;
        let tokens = batch
            .iter()
            .map(|row| {
                let token = parent.child_token();
                state.cancellations.insert(row.id.clone(), token.clone());
                token
            })
            .collect();
        Ok(tokens)
    }

    pub(super) async fn start(
        &self,
        progress: &mut Progress,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            // Enable the shared pause wakeup before checking the flag:
            // the store precedes the notify, so a pause landing
            // concurrently is either seen by the check below or wakes
            // this future -- never missed.
            let pause_handle = self.0.state.lock().unwrap().paused.clone();
            let pause_changed = pause_handle.1.notified();
            tokio::pin!(pause_changed);
            pause_changed.as_mut().enable();
            {
                let mut state = self.0.state.lock().unwrap();
                if !Arc::ptr_eq(&state.paused, &pause_handle) {
                    // The handle was adopted while enabling; restart so
                    // the wakeup is registered on the current one.
                    continue;
                }
                if cancel.is_cancelled() || state.paused.0.load(Ordering::SeqCst) {
                    return Ok(false);
                }
                let running = state
                    .running
                    .iter()
                    .filter(|id| state.records[*id].role == progress.role)
                    .count();
                if running < limit {
                    let mut updated = state.records.clone();
                    let row = updated
                        .get_mut(&progress.id)
                        .context("Delegation task disappeared")?;
                    row.status = "running".into();
                    row.started_at = super::now();
                    row.updated_at = row.started_at;
                    let started = row.clone();
                    persist(&self.0.path, &updated)?;
                    // Recheck after persisting: an ancestor's pause
                    // store does not take this ledger's lock and a
                    // cancellation may likewise land while the file
                    // was written. No await sits between this
                    // recheck and the insert below.
                    if cancel.is_cancelled() || state.paused.0.load(Ordering::SeqCst) {
                        return Ok(false);
                    }
                    *progress = started;
                    state.records = updated;
                    state.running.insert(progress.id.clone());
                    return Ok(true);
                }
            }
            tokio::select! {
                _ = changed => {}
                _ = pause_changed => {}
                _ = cancel.cancelled() => return Ok(false),
            }
        }
    }

    pub(super) fn finish(&self, mut progress: Progress) -> Result<Progress> {
        let mut state = self.0.state.lock().unwrap();
        if state
            .records
            .get(&progress.id)
            .is_some_and(|row| row.status == "cancelling")
        {
            progress.status = "interrupted".into();
        }
        progress.current_tool = None;
        progress.updated_at = super::now();
        state.cancellations.remove(&progress.id);
        state.running.remove(&progress.id);
        let id = progress.id.clone();
        state.records.insert(id.clone(), progress.clone());
        let saved = persist(&self.0.path, &state.records);
        if let Err(error) = &saved {
            progress.status = "failed".into();
            progress.summary = Some(format!("{error:#}"));
            state.records.insert(id, progress.clone());
        }
        self.0.changed.notify_waiters();
        saved?;
        Ok(progress)
    }
}

fn persist(path: &Path, records: &BTreeMap<String, Progress>) -> Result<()> {
    let parent = path
        .parent()
        .context("Conversation delegation file has no directory")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temporary, records)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    crate::history::persist_with_retry(temporary, path)
        .context("Could not save conversation delegations")?;
    Ok(())
}

#[tokio::test]
async fn recovery_marks_only_unfinished_owned_children_interrupted() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let mut running = Progress {
        id: "a".into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let mut settled = Progress {
        id: "b".into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let cancel = CancellationToken::new();
    let tokens = controls
        .enqueue(&[running.clone(), settled.clone()], &cancel)
        .unwrap();
    assert!(tokio::time::timeout(
        std::time::Duration::from_secs(3),
        controls.start(&mut running, 2, &tokens[0])
    ).await.unwrap().unwrap());
    settled.status = "completed".into();
    settled.summary = Some("A saved result".into());
    controls.finish(settled).unwrap();
    drop(controls);

    let recovered = DelegationControls::open(directory.path()).unwrap();
    assert!(!recovered.has_running_jobs());
    assert_eq!(recovered.list(Some("a"))[0].status, "interrupted");
    let rows = recovered.list(Some("b"));
    assert_eq!(rows[0].status, "completed");
    assert_eq!(rows[0].summary.as_deref(), Some("A saved result"));
    assert_eq!(recovered.cancel(Some("a")).unwrap(), 0);
}

#[test]
fn shutting_down_cancels_queued_work_and_prevents_new_work() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let task = Progress {
        id: "first".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let parent = CancellationToken::new();
    let tokens = controls.enqueue(&[task], &parent).unwrap();
    controls.interrupt_all();
    assert!(tokens[0].is_cancelled());
    assert!(!parent.is_cancelled());
    let late = Progress {
        id: "late".into(),
        status: "queued".into(),
        ..Default::default()
    };
    assert!(controls.enqueue(&[late], &parent).is_err());
}

#[tokio::test]
async fn a_concurrency_slot_is_shared_by_children_of_the_same_role() {
    use std::{pin::pin, time::Duration};

    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let task = |id: &str, role: &str| Progress {
        id: id.into(),
        role: role.into(),
        status: "queued".into(),
        ..Default::default()
    };
    let (mut first, mut second, mut other) = (
        task("first", "research"),
        task("second", "research"),
        task("other", "writer"),
    );
    let tokens = controls
        .enqueue(&[first.clone(), second.clone(), other.clone()], &CancellationToken::new())
        .unwrap();
    let deadline = Duration::from_secs(3);
    assert!(tokio::time::timeout(deadline, controls.start(&mut first, 1, &tokens[0]))
        .await.unwrap().unwrap());
    let mut queued = pin!(controls.start(&mut second, 1, &tokens[1]));
    assert!(futures_util::poll!(&mut queued).is_pending());
    assert!(tokio::time::timeout(deadline, controls.start(&mut other, 1, &tokens[2]))
        .await.unwrap().unwrap());
    first.status = "completed".into();
    controls.finish(first).unwrap();
    assert!(tokio::time::timeout(deadline, queued).await.unwrap().unwrap());
}

#[test]
fn when_the_ledger_cannot_save_a_result_its_live_status_reports_failure() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let mut task = Progress {
        id: "a".into(),
        status: "queued".into(),
        ..Default::default()
    };
    controls.enqueue(std::slice::from_ref(&task), &CancellationToken::new()).unwrap();
    let path = directory.path().join("delegations.json");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    task.status = "completed".into();
    let error = controls.finish(task).unwrap_err();
    assert!(!controls.has_running_jobs());
    let failed = controls.list(Some("a"));
    assert_eq!(failed[0].status, "failed");
    assert_eq!(failed[0].summary, Some(format!("{error:#}")));
}

#[tokio::test]
async fn paused_spawning_is_refused_while_a_running_child_is_unaffected() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let task = |id: &str| Progress {
        id: id.into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let (mut running, mut queued) = (task("running"), task("queued"));
    let tokens = controls
        .enqueue(&[running.clone(), queued.clone()], &CancellationToken::new())
        .unwrap();
    assert!(tokio::time::timeout(
        std::time::Duration::from_secs(3),
        controls.start(&mut running, 2, &tokens[0])
    )
    .await
    .unwrap()
    .unwrap());
    assert!(controls.set_paused(true));
    assert!(controls.is_paused());

    // New spawns are refused while paused, and a queued child does not start.
    let refused = controls
        .enqueue(&[task("late")], &CancellationToken::new())
        .unwrap_err();
    assert!(format!("{refused:#}").contains("paused"), "{refused:#}");
    assert!(!tokio::time::timeout(
        std::time::Duration::from_secs(3),
        controls.start(&mut queued, 2, &tokens[1])
    )
    .await
    .unwrap()
    .unwrap());

    // The already-running child is unaffected and settles normally.
    running.status = "completed".into();
    running.summary = Some("Kept running".into());
    let settled = controls.finish(running).unwrap();
    assert_eq!(settled.status, "completed");
    assert_eq!(controls.list(Some("queued"))[0].status, "queued");

    // Unpausing admits the queued child again.
    assert!(!controls.set_paused(false));
    assert!(!controls.is_paused());
    assert!(tokio::time::timeout(
        std::time::Duration::from_secs(3),
        controls.start(&mut queued, 2, &tokens[1])
    )
    .await
    .unwrap()
    .unwrap());
    assert_eq!(controls.list(Some("queued"))[0].status, "running");
}

#[tokio::test]
async fn a_delegation_pause_after_a_child_starts_reaches_the_child_ledger() {
    // Parent and child keep separate ledgers; the child adopts the
    // parent's pause flag at start, so a later pause on the parent
    // blocks the child's spawns instead of only seeding its first value.
    let parent_dir = tempfile::tempdir().unwrap();
    let child_dir = tempfile::tempdir().unwrap();
    let parent = DelegationControls::open(parent_dir.path()).unwrap();
    let child = DelegationControls::open(child_dir.path()).unwrap();
    child.adopt_paused_from(&parent);
    let task = |id: &str| Progress {
        id: id.into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let mut queued = task("queued");
    let tokens = child
        .enqueue(std::slice::from_ref(&queued), &CancellationToken::new())
        .unwrap();

    parent.set_paused(true);
    assert!(child.is_paused());
    let refused = child
        .enqueue(&[task("late")], &CancellationToken::new())
        .unwrap_err();
    assert!(format!("{refused:#}").contains("paused"), "{refused:#}");
    // A grandchild queued before the pause never starts while paused.
    assert!(!tokio::time::timeout(
        std::time::Duration::from_secs(3),
        child.start(&mut queued, 2, &tokens[0])
    )
    .await
    .unwrap()
    .unwrap());

    // Sharing is transitive down the subtree and lifts together.
    let grandchild_dir = tempfile::tempdir().unwrap();
    let grandchild = DelegationControls::open(grandchild_dir.path()).unwrap();
    grandchild.adopt_paused_from(&child);
    assert!(grandchild.is_paused());
    parent.set_paused(false);
    assert!(!child.is_paused() && !grandchild.is_paused());
    grandchild
        .enqueue(&[task("late")], &CancellationToken::new())
        .unwrap();
}

#[tokio::test]
async fn a_slot_waiting_child_settles_when_an_ancestor_pauses() {
    use std::{pin::pin, time::Duration};

    // The child ledger shares the parent's pause handle. A grandchild
    // parked waiting for a concurrency slot must be woken by an
    // ancestor pause and settle now (as if paused at entry) instead
    // of hanging until the running sibling finishes.
    let parent_dir = tempfile::tempdir().unwrap();
    let child_dir = tempfile::tempdir().unwrap();
    let parent = DelegationControls::open(parent_dir.path()).unwrap();
    let child = DelegationControls::open(child_dir.path()).unwrap();
    child.adopt_paused_from(&parent);
    let task = |id: &str| Progress {
        id: id.into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let (mut running, mut waiting) = (task("running"), task("waiting"));
    let tokens = child
        .enqueue(&[running.clone(), waiting.clone()], &CancellationToken::new())
        .unwrap();
    let deadline = Duration::from_secs(3);
    assert!(tokio::time::timeout(deadline, child.start(&mut running, 1, &tokens[0]))
        .await
        .unwrap()
        .unwrap());
    let settled = {
        let mut slot_wait = pin!(child.start(&mut waiting, 1, &tokens[1]));
        assert!(futures_util::poll!(&mut slot_wait).is_pending());

        // An unpause wakeup only rechecks: the slot is still taken, so
        // the waiter parks again instead of starting or settling.
        parent.set_paused(false);
        assert!(futures_util::poll!(&mut slot_wait).is_pending());

        parent.set_paused(true);
        tokio::time::timeout(deadline, &mut slot_wait)
            .await
            .expect("slot-waiting child must settle promptly when an ancestor pauses")
    };
    assert!(!settled.unwrap());
    assert_eq!(child.list(Some("waiting"))[0].status, "queued");
    assert_eq!(child.list(Some("running"))[0].status, "running");

    // Unpausing and freeing the slot admits the waiter again.
    parent.set_paused(false);
    let mut done = running.clone();
    done.status = "completed".into();
    child.finish(done).unwrap();
    assert!(tokio::time::timeout(deadline, child.start(&mut waiting, 1, &tokens[1]))
        .await
        .unwrap()
        .unwrap());
}

#[test]
fn an_unreadable_delegation_ledger_cannot_be_treated_as_empty() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("delegations.json");
    #[cfg(unix)]
    std::os::unix::fs::symlink("delegations.json", &path).unwrap();
    #[cfg(not(unix))]
    fs::create_dir(&path).unwrap();
    assert!(DelegationControls::open(directory.path()).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_landing_while_start_persists_still_refuses_the_slot() {
    use std::time::Duration;
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let mut task = Progress {
        id: "task".into(),
        role: "research".into(),
        status: "queued".into(),
        ..Default::default()
    };
    // A wide ledger makes the persist inside `start` write long enough
    // that the watcher below reliably cancels after the first check
    // and before the post-persist recheck: the persist temp file's
    // creation strictly precedes the recheck.
    let mut rows = vec![task.clone()];
    rows.extend((0..2_000).map(|i| Progress {
        id: format!("filler-{i}"),
        role: "writer".into(),
        status: "queued".into(),
        summary: Some("x".repeat(1024)),
        ..Default::default()
    }));
    let tokens = controls.enqueue(&rows, &CancellationToken::new()).unwrap();
    let spawned_controls = controls.clone();
    let token = tokens[0].clone();
    let watch_dir = directory.path().to_path_buf();
    let watch_token = tokens[0].clone();
    let canceller = std::thread::spawn(move || {
        loop {
            if let Ok(entries) = std::fs::read_dir(&watch_dir) {
                if entries
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().starts_with(".tmp"))
                {
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
        watch_token.cancel();
    });
    let handle = tokio::spawn(async move { spawned_controls.start(&mut task, 1, &token).await });
    let started = tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let _ = canceller.join();
    assert!(!started, "cancel landing during persist must refuse the slot");
    assert!(controls.list(Some("running")).is_empty());
}
