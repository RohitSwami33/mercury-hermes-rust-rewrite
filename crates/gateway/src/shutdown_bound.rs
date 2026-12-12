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
//! `serve` keeps its shorter outer bound as a backstop.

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
pub(super) async fn await_shutdown_group(
    phase: &str,
    bound: Duration,
    items: Vec<(String, ShutdownFuture)>,
) -> Vec<String> {
    use futures_util::future::FutureExt;
    let mut tasks: Vec<(String, JoinHandle<()>)> = items
        .into_iter()
        .map(|(name, future)| (name, tokio::spawn(future)))
        .collect();
    match tokio::time::timeout(
        bound,
        futures_util::future::join_all(tasks.iter_mut().map(|(_, task)| task)),
    )
    .await
    {
        Ok(results) => {
            for ((name, _), result) in tasks.iter().zip(results) {
                if let Err(error) = result {
                    eprintln!("gateway shutdown phase {phase} item {name} task failed: {error}");
                }
            }
            Vec::new()
        }
        Err(_) => {
            let mut unfinished = Vec::new();
            for (name, task) in &mut tasks {
                if task.is_finished() {
                    // Finished as the bound expired: surface a panic
                    // instead of misreporting the item as stuck.
                    if let Some(Err(error)) = (&mut *task).now_or_never() {
                        eprintln!("gateway shutdown phase {phase} item {name} task failed: {error}");
                    }
                } else {
                    task.abort();
                    eprintln!(
                        "gateway shutdown phase {phase} item {name} did not finish within \
                         {bound:?}; aborting it and continuing without it"
                    );
                    unfinished.push(name.clone());
                }
            }
            unfinished
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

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
}
