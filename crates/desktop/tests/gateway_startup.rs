use std::process::Command;

#[test]
fn help_and_version_are_available_without_initializing_a_profile() {
    for flag in ["--help", "--version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_mercury"))
            .arg(flag).env("MERCURY_DATA_DIR", "").output().unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.starts_with(concat!("Mercury ", env!("CARGO_PKG_VERSION"))));
        assert_eq!(text.contains("mercury gateway --help"), flag == "--help");
    }
}

#[test]
fn desktop_dispatches_gateway_help_and_consumes_the_launch_stamp() {
    let output = Command::new(env!("CARGO_BIN_EXE_mercury"))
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
