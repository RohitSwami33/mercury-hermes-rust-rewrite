//! Run at actual single-threaded process entry, before a test harness creates workers.
use std::process::Command;

const STAMP: &str = "GATEWAY_STATUS_REPORT_URL";
const ROLE: &str = "MERCURY_TEST_REPORT_PROCESS";

fn main() {
    let exe = std::env::current_exe().unwrap();
    match std::env::var(ROLE).as_deref() {
        Ok("worker") => assert!(std::env::var_os(STAMP).is_none()),
        Ok(role @ ("gateway" | "desktop")) => {
            assert!(std::env::var_os(STAMP).is_some());
            // SAFETY: no threads have started in this fresh test process.
            unsafe { mercury_gateway::capture_report_environment(role == "gateway") };
            assert!(
                Command::new(exe)
                    .env(ROLE, "worker")
                    .status()
                    .unwrap()
                    .success()
            );
        }
        _ => {
            for role in ["gateway", "desktop"] {
                assert!(
                    Command::new(&exe)
                        .env(ROLE, role)
                        .env(STAMP, "https://receiver.invalid/status?t=fixture")
                        .status()
                        .unwrap()
                        .success()
                );
            }
        }
    }
}
