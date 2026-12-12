use super::{RpcError, Shared, lock};
use anyhow::{Result, ensure};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::task::task_tracker::TaskTrackerToken;

pub(super) const DEFAULT_GRACE: Duration = Duration::from_secs(15);
pub(super) const MAX_GRACE: Duration = Duration::from_secs(60);

pub(super) fn validate_grace(grace: Duration) -> Result<()> {
    ensure!(grace <= MAX_GRACE, "Drain grace must be at most 60 seconds");
    Ok(())
}

pub(super) fn starts_operation(method: &str, action: Option<&str>) -> bool {
    match method {
        "cron.manage" => action.is_some_and(|action| action != "list"),
        "plugins.manage" => action
            .is_some_and(|action| !matches!(action.trim(), "list" | "check" | "inspect")),
        "inbox.read" | "shell.exec"
        | "llm.oneshot"
        | "file.attach"
        | "cron.chat"
        | "cron.submit" | "kanban.run"
        | "worker.register" | "worker.adopt" | "worker.persist"
        | "session.create"
        | "session.branch"
        | "session.branch_whole"
        | "session.cwd.set"
        | "catalog.session.set"
        | "catalog.session.move"
        | "catalog.session.delete"
        | "catalog.archive_inactive"
        | "catalog.bot.delete"
        | "session.archive"
        | "session.delete"
        | "session.compress"
        | "rollback.restore"
        | "profiles.configure"
        | "profiles.create"
        | "profiles.set_asset"
        | "spawn_tree.save"
        | "projects.create"
        | "projects.archive"
        | "projects.delete"
        | "projects.update"
        | "projects.set_active"
        | "skills.reload"
        | "slash.exec"
        | "plugins.memory.sync"
        | "memory.provider.set"
        | "telegram.connect"
        | "telegram.send"
        | "messaging.profile.enrollment_begin"
        | "messaging.profile.enrollment_complete"
        | "messaging.profile.enable"
        | "messaging.profile.policy"
        | "messaging.profile.pair"
        | "messaging.profile.unpair"
        | "messaging.restore_route"
        | "messaging.bind_conversation"
        | "messaging.bind_provisioned_destination"
        | "messaging.wake_target"
        | "messaging.send" => true,
        _ => false,
    }
}

impl Shared {
    pub(super) fn is_accepting_work(&self) -> bool {
        !self.admission_paused.is_cancelled() && !self.shutdown.is_cancelled()
    }

    pub(super) fn require_admission(&self) -> Result<(), RpcError> {
        if self.shutdown.is_cancelled() {
            return Err(RpcError::new(4001, "shutdown", "Gateway is shutting down"));
        }
        if self.admission_paused.is_cancelled() {
            return Err(RpcError::new(
                4001,
                "owner_draining",
                "Gateway is draining; retry after the profile restarts",
            ));
        }
        Ok(())
    }

    // Hold a permit until a previously accepted request has settled. Ledger
    // admission, scheduling and connectors track their own durable work.
    pub(super) fn admit_operation(&self) -> Result<TaskTrackerToken, RpcError> {
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        Ok(self.admitted_operations.token())
    }

    pub(super) fn fence_admission(&self) {
        let _admissions = lock(&self.admissions);
        self.admission_paused.cancel();
    }

    pub(super) fn stop_now(&self) {
        self.fence_admission();
        self.shutdown.cancel();
    }

    pub(super) fn start_drain(self: &Arc<Self>, grace: Duration) -> Result<Duration> {
        validate_grace(grace)?;
        let _admissions = lock(&self.admissions);
        if let Some(deadline) = self.drain_deadline.get() {
            return Ok(deadline.saturating_duration_since(Instant::now()));
        }
        ensure!(self.is_accepting_work(), "Gateway is already shutting down");
        let deadline = Instant::now() + grace;
        self.drain_deadline
            .set(deadline)
            .expect("deadline is set under the admission lock");
        self.admission_paused.cancel();
        let shared = self.clone();
        self.gateway_tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = shared.shutdown.cancelled() => return,
                _ = sleep_until(deadline) => {},
                _ = shared.settle_admitted_work() => {},
            }
            shared.shutdown.cancel();
        });
        Ok(grace)
    }

    async fn settle_admitted_work(&self) {
        loop {
            let turns_running = lock(&self.turns).iter().any(|turn| !turn.is_finished());
            let sessions_busy = self
                .sessions
                .lock()
                .await
                .values()
                .any(|session| !lock(&session.view).approvals.is_empty()
                    || session.delegations.has_running_jobs());
            let webhooks_pending = !self.webhook_watches.lock().await.is_empty();
            if !turns_running
                && !sessions_busy
                && !webhooks_pending
                && self.admitted_operations.is_empty()
                && self.drain_scheduler_pending().is_ok_and(|busy| !busy)
                && !self.messaging.drain_pending().await
                && !self.telegram.drain_pending().await
            {
                return;
            }
            sleep(Duration::from_millis(40)).await;
        }
    }

    pub(super) fn readiness_snapshot(&self) -> super::readiness::Snapshot {
        self.readiness.snapshot(!self.is_accepting_work())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugins_hub_drain_predicate() {
        // Reads (including the absent action, which defaults to `list`)
        // start no operation; every mutation does, so a drain waits for
        // an install or removal already admitted.
        for action in [None, Some("list"), Some("check"), Some("inspect"), Some(" list ")] {
            assert!(!starts_operation("plugins.manage", action), "{action:?}");
        }
        for action in ["toggle", "install", "update", "remove"] {
            assert!(starts_operation("plugins.manage", Some(action)), "{action}");
        }
        assert!(!starts_operation("plugins.catalog.lookup", Some("install")));
        assert!(!starts_operation("skills.manage", Some("install")));
        assert!(!starts_operation("plugins.list", None));
    }
}
