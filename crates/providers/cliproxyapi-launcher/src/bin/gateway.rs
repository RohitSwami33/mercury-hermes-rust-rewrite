use std::process::ExitCode;

fn main() -> anyhow::Result<ExitCode> {
    // SAFETY: this is the binary entry point, before any worker threads start.
    unsafe { mercury_gateway::capture_report_environment(true) };
    mercury_cliproxyapi_plugin::register();
    mercury_gateway::run()
}
