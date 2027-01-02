//! Shared EvoParseq protocol/session services with explicit Windows adapters.
#[cfg(windows)]
mod aac;
#[cfg(all(windows, feature = "native-encoders"))]
mod amf;
pub mod audio;
pub mod candidate_exchange;
#[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
mod clipboard;
#[cfg(all(target_os = "linux", feature = "linux-client"))]
pub use clipboard::Desktop as ClipboardDesktop;
#[cfg(windows)]
mod clipboard_windows;
#[cfg(windows)]
pub mod clock;
#[cfg(all(test, target_os = "linux", feature = "linux-client"))]
#[path = "../../../ci-tests/linux_session_backends.rs"]
mod test_backends;
#[cfg(all(test, target_os = "linux", feature = "linux-client"))]
use test_backends::{clock, sound};
pub mod config;
pub mod congestion;
#[path = "../../../shared/src/connection_settings.rs"]
pub mod connection_settings;
pub mod control;
pub mod cursor;
#[cfg(all(windows, feature = "host-capture"))]
mod cursorless_capture;
pub mod deadline;
#[cfg(all(windows, feature = "host-capture"))]
mod desktop_access;
#[cfg(all(windows, feature = "devices"))]
mod device_io;
#[cfg(all(windows, feature = "devices"))]
mod devices;
pub mod diagnostics;
#[cfg(all(windows, feature = "devices"))]
mod display_mode;
#[cfg(all(windows, feature = "devices"))]
mod display_power;
#[cfg(all(test, windows, feature = "native-encoders"))]
mod encoder_test;
#[cfg(all(windows, feature = "nvenc"))]
pub mod evohevc_sample;
pub mod fec;
pub mod gamepad;
#[cfg(windows)]
#[path = "../../../shared/src/gpu_windows.rs"]
pub mod gpu_windows;
pub mod h264;
pub mod host_status;
#[cfg(windows)]
pub mod identity;
mod link;
#[cfg(all(target_os = "linux", feature = "linux-client"))]
pub use link::wifi_interface;
#[cfg(windows)]
pub use link::wifi_scan_support;
pub mod load;
#[cfg(windows)]
pub mod load_windows;
pub mod media;
pub mod negotiation;
#[cfg(all(windows, feature = "nvenc"))]
mod nvenc;
pub mod pairing_qr;
pub mod presence;
pub mod protocol;
#[cfg(all(windows, feature = "native-encoders"))]
mod quicksync;
pub mod reassembly;
pub mod recovery;
mod relay_policy;
pub mod repair;
pub mod route;
pub mod secure;
#[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
mod services;
#[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
pub mod session;
pub mod signaling;
#[cfg(windows)]
pub mod sound;
pub mod subframe;
#[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
mod tailcat;
#[cfg(all(windows, feature = "host-capture"))]
pub use tailcat::child::run as run_tailcat_worker;
#[cfg(windows)]
pub use tailcat::register_tailcat_image;
pub mod transport;
#[cfg(all(windows, feature = "devices"))]
mod vdd;
#[cfg(all(windows, feature = "host-capture"))]
pub mod windows;

pub mod cursor_image;

#[cfg(windows)]
pub mod update_http;
pub mod updates;

/// Check a size-bounded component against its build-time pin.
#[cfg(windows)]
pub fn component_matches(bytes: &[u8], expected: &str) -> bool {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes)) == expected
}

#[cfg(all(test, windows))]
#[test]
fn component_digest_covers_all_bytes() {
    let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert!(component_matches(b"abc", digest));
    assert!(!component_matches(b"abc0", digest));
    assert!(!component_matches(b"ab", &digest[..32]));
}
