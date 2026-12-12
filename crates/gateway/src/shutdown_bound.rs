//! Bounds for the gateway shutdown tail.
//!
//! `RunningGateway::shutdown` also runs on hosted-profile and
//! control-plane drain paths, which have no outer deadline, so every
//! phase it awaits gets its own bound here: a stuck phase is logged by
//! name, its task is aborted where a handle exists, and shutdown moves
//! on. A timed-out phase is abandoned, not reported as an error, so a
//! stuck service cannot mask a successful exit. `serve` keeps its
//! shorter outer bound as a backstop.

use anyhow::{Context, Result};
use std::{future::Future, time::Duration};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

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
/// a timeout means other clones still hold the profile open.
pub(super) async fn await_profile_released(token: &CancellationToken, other_clones: usize) {
    await_profile_released_within(token, other_clones, SHUTDOWN_PHASE_TIMEOUT).await;
}

async fn await_profile_released_within(
    token: &CancellationToken,
    other_clones: usize,
    bound: Duration,
) {
    if tokio::time::timeout(bound, token.cancelled())
        .await
        .is_err()
    {
        eprintln!(
            "gateway shutdown phase profile_released did not finish within {bound:?}; \
             {other_clones} other Shared clone(s) still hold the profile"
        );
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
        await_profile_released_within(&token, 2, Duration::from_millis(50)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        // The bounded wait must not fabricate a release that never came.
        assert!(!token.is_cancelled());
    }
}
