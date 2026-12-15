//! Invoke the real instrumented executable without recording a desktop or
//! connecting to public relays. Every identity/file belongs to this fixture.
#![cfg(windows)]
use std::{
    path::Path,
    process::{Command, Output},
};
fn run(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_evoparseq-host"))
        .args(arguments)
        .output()
        .unwrap()
}
#[test]
fn executable_dispatch_is_bounded_and_does_not_replace_identity_or_recordings() {
    let version = run(&["--version"]);
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("EvoParseq Host {}", env!("CARGO_PKG_VERSION"))
    );
    let help = run(&[]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("video-only"));
    assert!(!run(&["unknown"]).status.success());
    let root = std::env::temp_dir().join(format!(
        "evoparseq-cli-fixture-{}",
        evoparseq_core::signaling::session_id().unwrap()
    ));
    std::fs::create_dir(&root).unwrap();
    let identity = root.join("synthetic.dpapi");
    let identity = identity.to_str().unwrap();
    assert!(run(&["init", identity]).status.success());
    let before = std::fs::read(identity).unwrap();
    assert!(!run(&["init", identity]).status.success());
    assert_eq!(std::fs::read(identity).unwrap(), before);
    let output = root.join("synthetic.h264");
    let output = output.to_str().unwrap();
    for frames in ["0", "601", "bad"] {
        assert!(!run(&["capture", output, frames]).status.success());
        assert!(!Path::new(output).exists());
    }
    // Existing output refuses capture before any native screen access.
    std::fs::write(output, b"synthetic existing recording").unwrap();
    assert!(!run(&["capture", output, "1"]).status.success());
    assert_eq!(
        std::fs::read(output).unwrap(),
        b"synthetic existing recording"
    );
    let config = root.join("absent.json");
    let config = config.to_str().unwrap();
    assert!(!run(&["serve", config]).status.success());
    let diagnostic = run(&["serve", config, "--diagnostics"]);
    assert!(!diagnostic.status.success());
    let diagnostic = String::from_utf8_lossy(&diagnostic.stderr);
    assert!(diagnostic.contains("diagnostic_schema=1 state=enabled"));
    assert!(!diagnostic.contains("invalid arguments"));
    assert!(run(&["--version", "--diagnostics"]).status.success());
    assert!(!run(&["receive", config, output]).status.success());
    std::fs::remove_file(identity).unwrap();
    std::fs::remove_file(output).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn tray_binary_offline_version_does_not_open_a_window_or_service_connection() {
    let output = Command::new(env!("CARGO_BIN_EXE_evoparseq-host-tray"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("EvoParseq host tray"));
}
