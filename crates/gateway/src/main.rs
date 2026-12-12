use std::process::ExitCode;

fn main() -> anyhow::Result<ExitCode> {
    // SAFETY: this is the binary entry point, before any runtime, plugin or worker starts.
    unsafe { mercury_gateway::capture_report_environment(true) };
    mercury_gateway::run()
}
