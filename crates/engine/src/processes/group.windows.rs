//! Windows job-object kill guard: dropping the child terminates the job.

use process_wrap::tokio::{ChildWrapper, CommandWrap, CommandWrapper};
use std::{
    future::Future,
    io::{self},
    pin::Pin,
    process::ExitStatus,
};

/// Child wrapper that terminates the whole job when dropped.
///
/// `KillOnDrop` alone only arms tokio's leader kill, and the upstream
/// `JobObjectChild` has no drop kill of its own (without
/// `KILL_ON_JOB_CLOSE` the job handle closing does not terminate
/// members), so grandchildren in the leader's job survived whenever
/// the owning future was dropped without an explicit `start_kill`.
/// This guard is registered last in `wrap_process_group`, making it
/// the outermost child wrapper; its drop calls `start_kill` on the
/// inner wrapper, which is job termination on Windows
/// (`JobObjectChild`, mirroring its existing kill-on-job-close
/// behavior when that limit is set). Errors are expected — the job
/// may already have exited and been reaped — and are ignored.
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

    fn process_handle(&self) -> Option<std::os::windows::io::BorrowedHandle<'_>> {
        GroupKillChild::inner(self).process_handle()
    }

    fn id(&self) -> Option<u32> {
        GroupKillChild::inner(self).id()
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
    command
        .wrap(process_wrap::tokio::CreationFlags(
            windows::Win32::System::Threading::CREATE_NO_WINDOW.0,
        ))
        .wrap(process_wrap::tokio::JobObject);
    command.wrap(GroupKillOnDrop);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn group_kill_child_delegates_process_handle() {
        use std::os::windows::io::AsRawHandle;
        let mut command = CommandWrap::with_new("ping", |cmd| {
            cmd.args(["-n", "31", "127.0.0.1"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        });
        command.wrap(process_wrap::tokio::JobObject);
        let child = command.spawn().expect("spawn sleeper");
        let pid = child.id().expect("leader pid");
        let mut wrapped = GroupKillChild { inner: Some(child) };
        assert_eq!(wrapped.id(), Some(pid));
        let handle = wrapped
            .process_handle()
            .expect("job child exposes a process handle");
        assert!(
            !handle.as_raw_handle().is_null(),
            "handle must be the real process handle"
        );
        wrapped.start_kill().expect("kill delegates");
        let _ = tokio::time::timeout(Duration::from_secs(5), wrapped.wait()).await;
    }

    #[tokio::test]
    async fn group_kill_on_drop_wrapped_child_exposes_process_handle() {
        use std::os::windows::io::AsRawHandle;
        let mut command = CommandWrap::with_new("ping", |cmd| {
            cmd.args(["-n", "31", "127.0.0.1"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        });
        command.wrap(process_wrap::tokio::JobObject);
        command.wrap(GroupKillOnDrop);
        let mut child = command.spawn().expect("spawn sleeper");
        let handle = child
            .process_handle()
            .expect("group-killed child exposes a process handle");
        assert!(
            !handle.as_raw_handle().is_null(),
            "handle must be the real process handle"
        );
        child.start_kill().expect("kill delegates");
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    }

    #[tokio::test]
    async fn group_kill_child_try_wait_delegates() {
        let mut command = CommandWrap::with_new("ping", |cmd| {
            cmd.args(["-n", "31", "127.0.0.1"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        });
        command.wrap(process_wrap::tokio::JobObject);
        let child = command.spawn().expect("spawn sleeper");
        let mut wrapped = GroupKillChild { inner: Some(child) };
        assert_eq!(
            wrapped.try_wait().expect("try_wait on running child"),
            None,
            "running child must not report an exit"
        );
        wrapped.start_kill().expect("kill delegates");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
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
        assert!(!status.success(), "killed sleeper must exit");
    }

    #[tokio::test]
    async fn windows_dropping_group_kill_child_kills_child() {
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_OBJECT_0},
            System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
        };
        // Exercise `GroupKillChild::drop` directly, without `KillOnDrop`
        // (so the job has no kill-on-close limit): wrap only the job,
        // install the guard by hand, duplicate a wait handle to the
        // child process, then drop the guard and require termination.
        let mut command = CommandWrap::with_new("ping", |cmd| {
            cmd.args(["-n", "31", "127.0.0.1"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        });
        command.wrap(process_wrap::tokio::JobObject);
        command.wrap(GroupKillOnDrop);
        let child = command.spawn().expect("spawn sleeper");
        let pid = child.id().expect("leader pid");
        let wait_handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
            .expect("open wait handle before drop");
        assert_ne!(
            wait_handle,
            HANDLE(std::ptr::null_mut()),
            "wait handle must be valid"
        );
        drop(child);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let waited = loop {
            let result = unsafe { WaitForSingleObject(wait_handle, 100) };
            if result == WAIT_OBJECT_0 {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(
            waited,
            "child must terminate when the group kill guard is dropped"
        );
    }
}
