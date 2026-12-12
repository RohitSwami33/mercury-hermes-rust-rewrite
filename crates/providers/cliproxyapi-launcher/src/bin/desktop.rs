#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: this is the binary entry point, before any worker threads start.
    unsafe { mercury_desktop::capture_launch_environment() };
    mercury_cliproxyapi_plugin::register();
    mercury_desktop::run()
}
