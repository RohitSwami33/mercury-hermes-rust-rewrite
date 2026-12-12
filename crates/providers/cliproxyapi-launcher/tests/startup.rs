#[cfg(any(feature = "desktop", feature = "gateway"))]
fn check_gateway_startup(binary: &str) {
    let output = std::process::Command::new(binary)
        .args(["gateway", "--help"])
        .env("GATEWAY_STATUS_REPORT_URL", "invalid-launch-stamp")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("--hosted-rooms"));
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostic.contains("Ignoring malformed GATEWAY_STATUS_REPORT_URL"));
    assert!(!diagnostic.contains("invalid-launch-stamp"));
}

#[cfg(feature = "desktop")]
#[test]
fn desktop_dispatches_the_gateway_role_with_launch_configuration() {
    check_gateway_startup(env!("CARGO_BIN_EXE_mercury-cliproxyapi-desktop"));
}

#[cfg(feature = "gateway")]
#[test]
fn gateway_dispatches_with_launch_configuration() {
    check_gateway_startup(env!("CARGO_BIN_EXE_mercury-cliproxyapi-gateway"));
}
