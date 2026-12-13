//! Unix process-group kill guard: dropping the child kills the whole group.

use process_wrap::tokio::{ChildWrapper, CommandWrap, CommandWrapper};
use std::{
    future::Future,
    io::{self},
    pin::Pin,
    process::ExitStatus,
};

/// Child wrapper that kills the whole process group when dropped.
///
/// `KillOnDrop` alone only arms tokio's leader kill, and the upstream
/// `ProcessGroupChild` has no drop kill, so grandchildren in the
/// leader's process group survived whenever the owning future was
/// dropped without an explicit `start_kill`. This guard is registered
/// last in `wrap_process_group`, making it the outermost child
/// wrapper; its drop calls `start_kill` on the inner wrapper, which
/// is `killpg(SIGKILL)` on Unix (`ProcessGroupChild`). Errors are
/// expected — the group may already have exited and been reaped —
/// and are ignored.
#[derive(Debug)]
pub(super) struct GroupKillChild {
    inner: Option<Box<dyn ChildWrapper>>,
}

impl GroupKillChild {
    fn inner(&self) -> &dyn ChildWrapper {
        self.inner
            .as_deref()
            .expect("group child is present until into_inner")
    }

    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        self.inner
            .as_deref_mut()
            .expect("group child is present until into_inner")
    }
}

impl Drop for GroupKillChild {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.as_deref_mut() {
            let _ = inner.start_kill();
        }
    }
}

impl ChildWrapper for GroupKillChild {
    fn inner(&self) -> &dyn ChildWrapper {
        GroupKillChild::inner(self)
    }

    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        GroupKillChild::inner_mut(self)
    }

    fn into_inner(mut self: Box<Self>) -> Box<dyn ChildWrapper> {
        // Taking the child disarms the drop kill, matching the
        // unwrapping contract of the inner wrappers (the caller now
        // owns the child and its cleanup).
        self.inner.take().expect("group child is present")
    }

    fn id(&self) -> Option<u32> {
        GroupKillChild::inner(self).id()
    }

    fn signal(&self, sig: i32) -> io::Result<()> {
        GroupKillChild::inner(self).signal(sig)
    }

    fn start_kill(&mut self) -> io::Result<()> {
        GroupKillChild::inner_mut(self).start_kill()
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        GroupKillChild::inner_mut(self).try_wait()
    }

    fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
        GroupKillChild::inner_mut(self).wait()
    }
}

/// Command wrapper installing [`GroupKillChild`] as the outermost
/// child wrapper (wrappers stack in registration order).
#[derive(Debug)]
pub(super) struct GroupKillOnDrop;

impl CommandWrapper for GroupKillOnDrop {
    fn wrap_child(
        &mut self,
        child: Box<dyn ChildWrapper>,
        _core: &CommandWrap,
    ) -> io::Result<Box<dyn ChildWrapper>> {
        Ok(Box::new(GroupKillChild { inner: Some(child) }))
    }
}

pub(super) fn wrap(command: &mut CommandWrap) {
    command.wrap(process_wrap::tokio::ProcessGroup::leader());
    command.wrap(GroupKillOnDrop);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn dropping_the_child_kills_the_whole_process_group() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        // The leader backgrounds a grandchild, prints its pid, then
        // parks. Dropping the child handle (the owning-future-abort
        // path) must kill the grandchild too, not just the leader.
        let mut command = CommandWrap::with_new("/bin/bash", |cmd| {
            cmd.args(["-c", "sleep 60 & echo GRANDCHILD:$!; exec sleep 60"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .stdin(std::process::Stdio::null());
        });
        super::super::wrap_process_group(&mut command);
        let mut child = command.spawn().expect("spawn leader");
        let stdout = child.stdout().take().expect("leader stdout");
        let mut lines = BufReader::new(stdout).lines();
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("grandchild pid line within bound")
            .expect("read grandchild pid line")
            .expect("grandchild pid line present");
        let grandchild: i32 = line
            .strip_prefix("GRANDCHILD:")
            .expect("pid line prefix")
            .trim()
            .parse()
            .expect("grandchild pid");
        let alive = |pid: i32| unsafe { libc::kill(pid, 0) == 0 };
        assert!(alive(grandchild), "grandchild running before drop");
        drop(child);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive(grandchild) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let survived = alive(grandchild);
        if survived {
            // Test cleanup only; the assertion below reports the leak.
            unsafe {
                libc::kill(grandchild, libc::SIGKILL);
            }
        }
        assert!(!survived, "grandchild survived the child drop");
    }

    #[tokio::test]
    async fn dropping_group_kill_child_kills_process_group() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        // Exercise `GroupKillChild::drop` directly, without `KillOnDrop`:
        // wrap only the process group, install the guard by hand, then
        // drop the guard and require the whole group to die.
        let mut command = CommandWrap::with_new("/bin/bash", |cmd| {
            cmd.args(["-c", "sleep 60 & echo GRANDCHILD:$!; exec sleep 60"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .stdin(std::process::Stdio::null());
        });
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        let child = command.spawn().expect("spawn leader");
        let mut wrapped = GroupKillChild { inner: Some(child) };
        let stdout = wrapped.stdout().take().expect("leader stdout");
        let mut lines = BufReader::new(stdout).lines();
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("grandchild pid line within bound")
            .expect("read grandchild pid line")
            .expect("grandchild pid line present");
        let grandchild: i32 = line
            .strip_prefix("GRANDCHILD:")
            .expect("pid line prefix")
            .trim()
            .parse()
            .expect("grandchild pid");
        let alive = |pid: i32| unsafe { libc::kill(pid, 0) == 0 };
        assert!(alive(grandchild), "grandchild running before drop");
        drop(wrapped);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive(grandchild) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let survived = alive(grandchild);
        if survived {
            unsafe {
                libc::kill(grandchild, libc::SIGKILL);
            }
        }
        assert!(!survived, "grandchild survived the group kill drop");
    }

    #[tokio::test]
    async fn group_kill_child_delegates_id_and_signal() {
        let mut command = CommandWrap::with_new("sleep", |cmd| {
            cmd.arg("60")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        });
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        let child = command.spawn().expect("spawn sleeper");
        let pid = child.id().expect("leader pid");
        let mut wrapped = GroupKillChild { inner: Some(child) };
        assert_eq!(wrapped.id(), Some(pid));
        wrapped
            .signal(libc::SIGTERM)
            .expect("signal delegates to the group");
        let status = tokio::time::timeout(Duration::from_secs(5), wrapped.wait())
            .await
            .expect("wait within bound")
            .expect("wait succeeds");
        assert!(!status.success(), "signalled sleeper must exit");
    }

    #[tokio::test]
    async fn group_kill_child_try_wait_delegates() {
        let mut command = CommandWrap::with_new("sh", |cmd| {
            cmd.args(["-c", "sleep 2"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        });
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        let child = command.spawn().expect("spawn sleeper");
        let mut wrapped = GroupKillChild { inner: Some(child) };
        assert_eq!(
            wrapped.try_wait().expect("try_wait on running child"),
            None,
            "running child must not report an exit"
        );
        wrapped
            .signal(libc::SIGTERM)
            .expect("signal delegates to the group");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let status = loop {
            if let Some(status) = wrapped.try_wait().expect("try_wait polls") {
                break status;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "try_wait must report the exit within bound"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(!status.success(), "signalled sleeper must exit");
        drop(wrapped);
    }
}
