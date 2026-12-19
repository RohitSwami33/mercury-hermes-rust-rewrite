//! Run desktop fixtures in a child process with its own temporary profile.
use super::isolated_command;

/// Desktop startup selects its profile from the process environment.
/// Reruns the calling test alone in a child process with a new empty profile, because the desktop
/// profile is process-wide. Returns `true` in the child, where the test body runs, and `false` in the
/// parent once the child passed. The test is found by its thread name, so call it on the test thread.
pub(crate) fn in_isolated_profile() -> bool {
    in_profile_with(&[])
}

pub(crate) fn in_profile_with(vars: &[(&str, &str)]) -> bool {
    const CHILD: &str = "MERCURY_ISOLATED_UI_TEST";
    let current = std::thread::current();
    let name = current.name().unwrap();
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return true;
    }
    let scratch = tempfile::tempdir().unwrap();
    let profile = scratch.path().join("native");
    std::fs::create_dir(&profile).unwrap();
    let result = isolated_command()
        .args(["--exact", name, "--include-ignored", "--nocapture"])
        .env(CHILD, name)
        .env("MERCURY_DATA_DIR", &profile)
        .env("HERMES_HOME", scratch.path().join("stock"))
        .env("TZ", "America/New_York")
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    // A filter that matches nothing also exits 0, so require the one test to have run.
    assert!(
        result.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{name} failed in its isolated profile:\n{stdout}\n{}",
        String::from_utf8_lossy(&result.stderr),
    );
    false
}


pub(crate) fn isolated_ui_test(run: impl FnOnce()) {
    if in_isolated_profile() {
        run();
    }
}
