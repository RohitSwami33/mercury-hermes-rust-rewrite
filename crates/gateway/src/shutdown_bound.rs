//! Bounds for the gateway shutdown tail.
//!
//! `RunningGateway::shutdown` also runs on hosted-profile and
//! control-plane drain paths, which have no outer deadline, so every
//! phase it awaits gets its own bound here: a stuck phase is logged by
//! name, its task is aborted where a handle exists, and shutdown moves
//! on. A timed-out service phase is abandoned and logged, so a stuck
//! service cannot mask a successful exit; but a profile that was never
//! released, or a hosted profile abandoned by the host wait, is
//! reported to the caller as a failure instead of false success.
//! `serve` keeps its outer bound as a backstop above these phases.

use anyhow::{Context, Result};
use std::{future::Future, pin::Pin, time::Duration};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// One shutdown item future (`Send`, so it can run as its own task).
pub(super) type ShutdownFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Generous per-phase bound: healthy phases finish in milliseconds, so
/// only a genuinely stuck service pays the full wait. The top-level
/// phases (scheduler, listener, services, profile release) are bounded
/// by this each, so `shutdown` as a whole cannot outlive roughly four
/// phases plus the bounded service phases nested inside `services`.
pub(super) const SHUTDOWN_PHASE_TIMEOUT: Duration = Duration::from_secs(5);

fn log_timeout(phase: &str, bound: Duration) {
    eprintln!(
        "gateway shutdown phase {phase} did not finish within {bound:?}; continuing without it"
    );
}

/// Await a task with a bound, aborting it on timeout. Returns
/// `Ok(Some(output))` when the task finished, `Ok(None)` on timeout,
/// and the join failure (with `join_context`) when the task panicked.
pub(super) async fn await_shutdown_task<T>(
    phase: &str,
    join_context: &str,
    task: &mut JoinHandle<T>,
) -> Result<Option<T>> {
    await_shutdown_task_within(phase, join_context, SHUTDOWN_PHASE_TIMEOUT, task).await
}

async fn await_shutdown_task_within<T>(
    phase: &str,
    join_context: &str,
    bound: Duration,
    task: &mut JoinHandle<T>,
) -> Result<Option<T>> {
    match tokio::time::timeout(bound, &mut *task).await {
        Ok(joined) => joined.context(join_context.to_owned()).map(Some),
        Err(_) => {
            // The deadline raced a finish: keep the task's real result
            // instead of reporting a timeout for work that completed.
            if task.is_finished() {
                return (&mut *task)
                    .await
                    .context(join_context.to_owned())
                    .map(Some);
            }
            task.abort();
            log_timeout(phase, bound);
            Ok(None)
        }
    }
}

/// Await a phase that has no task handle to abort (service shutdown
/// futures). On timeout the future is dropped at its current await
/// point and `None` is returned.
pub(super) async fn await_shutdown_phase<T>(
    phase: &str,
    future: impl Future<Output = T>,
) -> Option<T> {
    await_shutdown_phase_within(phase, SHUTDOWN_PHASE_TIMEOUT, future).await
}

async fn await_shutdown_phase_within<T>(
    phase: &str,
    bound: Duration,
    future: impl Future<Output = T>,
) -> Option<T> {
    match tokio::time::timeout(bound, future).await {
        Ok(output) => Some(output),
        Err(_) => {
            log_timeout(phase, bound);
            None
        }
    }
}

/// Wait for the profile-release signal with a bound. The signal only
/// fires once the last `Shared` clone (and its drop guard) is gone, so
/// a timeout means other clones still hold the profile open. Returns
/// whether the profile was released; `other_clones` is sampled again
/// at timeout-log time so the log names the clones that remain then,
/// not the count from before the wait.
pub(super) async fn await_profile_released(
    token: &CancellationToken,
    other_clones: impl Fn() -> usize,
) -> bool {
    await_profile_released_within(token, other_clones, SHUTDOWN_PHASE_TIMEOUT).await
}

async fn await_profile_released_within(
    token: &CancellationToken,
    other_clones: impl Fn() -> usize,
    bound: Duration,
) -> bool {
    if tokio::time::timeout(bound, token.cancelled()).await.is_ok() {
        return true;
    }
    eprintln!(
        "gateway shutdown phase profile_released did not finish within {bound:?}; \
         {} other Shared clone(s) still hold the profile",
        other_clones()
    );
    false
}

/// Await a group of shutdown items concurrently under one collective
/// bound, instead of paying the bound once per item in sequence.
/// Returns the names of items that did not finish (each is logged and
/// aborted); a panicked item is logged distinctly and counts as
/// finished, matching the single-phase helpers.
///
/// Items live in a `JoinSet` owned by this future: if the caller drops
/// or aborts this future (for example an outer teardown deadline
/// firing), the set is dropped with it and aborts every item, so no
/// item outlives its parent as a detached task.
pub(super) async fn await_shutdown_group(
    phase: &str,
    bound: Duration,
    items: Vec<(String, ShutdownFuture)>,
) -> Vec<String> {
    use futures_util::future::FutureExt;
    use std::panic::AssertUnwindSafe;
    use tokio::task::JoinSet;
    // Item outcomes carry the item name (panics are caught inside the
    // item, so a finished item always reports which one it was).
    type Outcome = (String, Result<(), Box<dyn std::any::Any + Send>>);
    let mut pending: Vec<String> = items.iter().map(|(name, _)| name.clone()).collect();
    let mut tasks: JoinSet<Outcome> = JoinSet::new();
    for (name, future) in items {
        tasks.spawn(async move {
            let caught = AssertUnwindSafe(future).catch_unwind().await;
            (name, caught)
        });
    }
    let mut log_outcome = |phase: &str, (name, result): Outcome| {
        if let Err(payload) = result {
            let detail = if let Some(message) = payload.downcast_ref::<String>() {
                format!("panic: {message}")
            } else if let Some(message) = payload.downcast_ref::<&str>() {
                format!("panic: {message}")
            } else {
                "panic".to_owned()
            };
            eprintln!("gateway shutdown phase {phase} item {name} task failed: {detail}");
        }
        pending.retain(|waiting| waiting != &name);
    };
    let collect = async {
        while let Some(outcome) = tasks.join_next().await {
            match outcome {
                Ok(outcome) => log_outcome(phase, outcome),
                Err(error) => {
                    eprintln!("gateway shutdown phase {phase} task failed: {error}");
                }
            }
        }
    };
    if tokio::time::timeout(bound, collect).await.is_err() {
        // Items that finished as the bound expired are collected and
        // logged instead of being misreported as stuck (the
        // `is_finished` preservation of the previous implementation).
        loop {
            match Box::pin(tasks.join_next()).now_or_never() {
                Some(Some(Ok(outcome))) => log_outcome(phase, outcome),
                Some(Some(Err(error))) => {
                    eprintln!("gateway shutdown phase {phase} task failed: {error}");
                }
                _ => break,
            }
        }
        for name in &pending {
            eprintln!(
                "gateway shutdown phase {phase} item {name} did not finish within \
                 {bound:?}; aborting it and continuing without it"
            );
        }
        tasks.abort_all();
        return pending;
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use crate::{Config, Gateway, GatewayConfig, RunningGateway, lock};

    async fn gateway_with_stalled_turn()
    -> (tempfile::TempDir, RunningGateway, tokio::task::AbortHandle) {
        let profile = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
            .await
            .unwrap();
        let shared = gateway.shared.clone();
        let stalled = tokio::spawn(async move {
            let _owner = shared;
            std::future::pending::<()>().await;
        });
        let handle = stalled.abort_handle();
        lock(&gateway.shared.turns).push(stalled);
        (profile, gateway, handle)
    }

    async fn install_stalled_worker(
        gateway: &RunningGateway,
        slot: &std::sync::Mutex<Option<JoinHandle<()>>>,
    ) -> tokio::task::AbortHandle {
        let shared = gateway.shared.clone();
        let worker = tokio::spawn(async move {
            let _owner = shared;
            std::future::pending::<()>().await;
        });
        let handle = worker.abort_handle();
        let previous = lock(slot).replace(worker);
        if let Some(previous) = previous {
            previous.abort();
            let _ = previous.await;
        }
        handle
    }

    #[tokio::test]
    async fn shutdown_releases_profile_with_delayed_sessions_and_stalled_memory() {
        let profile = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
            .await
            .unwrap();
        let shared = gateway.shared.clone();
        let capture = install_stalled_worker(&gateway, &shared.memory_task).await;
        let python = install_stalled_worker(&gateway, &shared.python_memory.task).await;
        let sessions = shared.sessions.lock().await;
        let shutdown = tokio::spawn(gateway.shutdown());
        shared.shutdown.cancelled().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(sessions);
        drop(shared);
        shutdown.await.unwrap().unwrap();
        assert!(capture.is_finished());
        assert!(python.is_finished());
        assert!(crate::owner::try_profile_lock(profile.path()).unwrap().is_some());
    }

    #[tokio::test]
    async fn cancelling_before_memory_wait_aborts_both_workers() {
        let profile = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
            .await
            .unwrap();
        let capture = install_stalled_worker(&gateway, &gateway.shared.memory_task).await;
        let python = install_stalled_worker(&gateway, &gateway.shared.python_memory.task).await;
        let sessions = gateway.shared.sessions.lock().await;
        assert!(tokio::time::timeout(
            Duration::from_millis(50),
            gateway.shared.stop_turns(),
        ).await.is_err());
        drop(sessions);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !capture.is_finished() || !python.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("memory workers outlived the cancelled shutdown phase");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stop_turns_consumes_finished_results_once_and_aborts_stalled_turns() {
        let (_profile, gateway, stalled) = gateway_with_stalled_turn().await;
        let finished = tokio::spawn(async {});
        while !finished.is_finished() {
            tokio::task::yield_now().await;
        }
        lock(&gateway.shared.turns).insert(0, finished);
        gateway.shared.stop_turns().await;
        gateway.shutdown().await.unwrap();
        assert!(stalled.is_finished());
    }

    #[tokio::test]
    async fn shutdown_releases_profile_after_delayed_session_lock_and_stalled_turn() {
        let (profile, gateway, stalled) = gateway_with_stalled_turn().await;
        let shared = gateway.shared.clone();
        let sessions = shared.sessions.lock().await;
        let shutdown = tokio::spawn(gateway.shutdown());
        shared.shutdown.cancelled().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(sessions);
        drop(shared);
        shutdown.await.unwrap().unwrap();
        assert!(stalled.is_finished());
        assert!(
            crate::owner::try_profile_lock(profile.path())
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn cancelling_stop_turns_while_waiting_for_sessions_aborts_owned_turns() {
        let (_profile, gateway, stalled) = gateway_with_stalled_turn().await;
        let sessions = gateway.shared.sessions.lock().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gateway.shared.stop_turns(),)
                .await
                .is_err()
        );
        drop(sessions);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !stalled.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancelled supervisor left the turn running");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_task_timeout_aborts_the_task() {
        let mut task = tokio::spawn(std::future::pending::<()>());
        let started = Instant::now();
        let result = await_shutdown_task_within(
            "test-slow",
            "test task failed",
            Duration::from_millis(50),
            &mut task,
        )
        .await
        .unwrap();
        assert!(result.is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
        // The abort was issued, so the handle now resolves as cancelled.
        assert!(task.await.is_err());
    }

    #[tokio::test]
    async fn shutdown_task_returns_output_of_a_finished_task() {
        let mut task = tokio::spawn(async { 7 });
        let output = await_shutdown_task_within(
            "test-fast",
            "test task failed",
            Duration::from_secs(5),
            &mut task,
        )
        .await
        .unwrap();
        assert_eq!(output, Some(7));
    }

    #[tokio::test]
    async fn shutdown_task_propagates_join_failure_with_context() {
        let mut task = tokio::spawn(async {
            panic!("boom");
        });
        let error = await_shutdown_task_within(
            "test-panic",
            "test task failed",
            Duration::from_secs(5),
            &mut task,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("test task failed"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn shutdown_phase_timeout_drops_a_stuck_future() {
        let started = Instant::now();
        let output = await_shutdown_phase_within(
            "test-pending",
            Duration::from_millis(50),
            std::future::pending::<()>(),
        )
        .await;
        assert!(output.is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn profile_released_wait_is_bounded_when_clones_remain() {
        let token = CancellationToken::new();
        let started = Instant::now();
        let released =
            await_profile_released_within(&token, || 2, Duration::from_millis(50)).await;
        assert!(!released);
        assert!(started.elapsed() < Duration::from_secs(2));
        // The bounded wait must not fabricate a release that never came.
        assert!(!token.is_cancelled());
    }

    #[tokio::test]
    async fn profile_released_wait_reports_a_release() {
        let token = CancellationToken::new();
        token.cancel();
        let released =
            await_profile_released_within(&token, || 0, Duration::from_millis(50)).await;
        assert!(released);
    }

    #[tokio::test]
    async fn shutdown_group_bounds_all_items_collectively() {
        let started = Instant::now();
        let items: Vec<(String, ShutdownFuture)> = (0..3)
            .map(|index| {
                (
                    format!("item{index}"),
                    Box::pin(std::future::pending::<()>()) as ShutdownFuture,
                )
            })
            .collect();
        let unfinished =
            await_shutdown_group("test-group", Duration::from_millis(50), items).await;
        assert_eq!(unfinished, ["item0", "item1", "item2"]);
        // One collective bound, not one bound per item.
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn shutdown_group_returns_no_unfinished_for_completed_items() {
        let items: Vec<(String, ShutdownFuture)> = vec![
            ("done".into(), Box::pin(async {}) as ShutdownFuture),
            (
                "panics".into(),
                Box::pin(async {
                    if true {
                        panic!("group boom");
                    }
                }) as ShutdownFuture,
            ),
        ];
        let unfinished =
            await_shutdown_group("test-group", Duration::from_secs(5), items).await;
        assert!(unfinished.is_empty());
    }

    #[tokio::test]
    async fn dropping_the_group_future_aborts_its_items() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct FlagOnDrop(Arc<AtomicBool>);
        impl Drop for FlagOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let item_flag = dropped.clone();
        let items: Vec<(String, ShutdownFuture)> = vec![(
            "victim".into(),
            Box::pin(async move {
                let _flag = FlagOnDrop(item_flag);
                std::future::pending::<()>().await;
            }) as ShutdownFuture,
        )];
        let group = tokio::spawn(await_shutdown_group(
            "test-group",
            Duration::from_secs(60),
            items,
        ));
        // Let the item start and park on its pending await.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!dropped.load(Ordering::SeqCst));
        group.abort();
        let _ = group.await;
        // Aborting the parent future drops the JoinSet, which aborts
        // the item; its future is dropped at its await point.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dropped.load(Ordering::SeqCst) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(dropped.load(Ordering::SeqCst), "item survived parent abort");
    }
}
