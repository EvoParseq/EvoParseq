#![cfg_attr(windows, windows_subsystem = "windows")]
#![warn(unused_crate_dependencies)]
// Integration-only TLS fixtures are compiled as separate test crates.
#[cfg(test)]
use {rcgen as _, rustls as _, tokio_rustls as _};

const APP_TITLE: &str = "EvoParseq";
mod about;
pub mod app_style;
mod attempt;
#[cfg(windows)]
mod audio_endpoint_windows;
#[path = "../../shared/src/audio_layout.rs"]
mod audio_layout;
#[cfg(windows)]
mod audio_output;
#[path = "../../shared/src/audio_recovery.rs"]
mod audio_recovery;
#[path = "../../shared/src/audio_stream.rs"]
mod audio_stream;
#[cfg(windows)]
mod audio_windows;
#[cfg(windows)]
mod branding;
mod clipboard_sync;
#[cfg(any(target_os = "android", test))]
#[path = "../../shared/src/codec_initialization.rs"]
mod codec_initialization;
mod connection_settings;
#[cfg(windows)]
mod connection_settings_ui;
mod control;
#[cfg(test)]
mod crypto_policy_tests;
#[cfg(windows)]
mod cursor;
#[cfg(any(windows, test))]
#[path = "../../shared/src/cursor_pixels.rs"]
mod cursor_pixels;
#[cfg(test)]
mod data_only_policy_tests;
#[cfg(any(windows, test))]
mod display_stream;
#[path = "../../shared/src/event_log.rs"]
mod event_log;
mod event_queue;
#[cfg(windows)]
#[path = "../../shared/src/frame_timing.rs"]
mod frame_timing;
#[cfg(windows)]
mod fullscreen;
#[cfg(windows)]
#[path = "../../shared/src/gpu_windows.rs"]
mod gpu_windows;
#[cfg(all(windows, feature = "lowlat"))]
mod hid_input;
mod hid_policy;
mod input;
mod input_state;
#[cfg(windows)]
mod input_windows;
#[cfg(windows)]
mod interop_session;
#[cfg(windows)]
mod loading_windows;
#[path = "../../shared/src/connection_settings.rs"]
pub mod presentation_settings;
pub mod stream_loading;
#[cfg(windows)]
#[path = "../../shared/src/video_surface_windows.rs"]
mod video_surface_windows;
// Exercise the shared Linux/Android Phaze binding in the native Windows test
// suite too, using isolated fixtures rather than live sessions.
#[cfg(all(test, windows))]
mod interop_client;
#[cfg(windows)]
mod keyboard_grab;
mod lifecycle;
#[cfg(all(windows, feature = "lowlat"))]
#[path = "bud_attempt.rs"]
mod lowlat_attempt;
#[cfg(all(windows, feature = "lowlat"))]
mod lowlat_ingress;
#[cfg(all(windows, feature = "lowlat"))]
#[path = "bud_media.rs"]
mod lowlat_media;
#[cfg(feature = "lowlat")]
#[path = "bud_routes.rs"]
mod lowlat_routes;
mod media_ingress;
#[cfg(windows)]
#[path = "../../shared/src/media_scheduling.rs"]
mod media_scheduling;
#[cfg(windows)]
mod native_core;
#[cfg(windows)]
mod native_wire;
mod network_settings;
#[cfg(windows)]
#[path = "../../shared/src/nvidia_vsr.rs"]
mod nvidia_vsr;
#[cfg(windows)]
mod performance;
mod platform;
#[cfg(windows)]
mod platform_windows;
mod rtc_configuration;
mod secure_storage;
mod session_controls;
#[cfg(windows)]
mod session_preferences;
#[cfg(windows)]
mod settings_model;
mod signaling;
#[cfg(windows)]
mod stats;
mod stats_recent;
#[cfg(windows)]
mod stats_ui;
#[cfg(windows)]
mod stats_view;
mod transport;
mod turn_configuration;
mod updater;
#[cfg(windows)]
mod updater_ui;
#[path = "../../shared/src/video_color.rs"]
mod video_color;
#[cfg(test)]
#[path = "../../shared/src/video_format.rs"]
mod video_format;
#[path = "../../shared/src/video_output.rs"]
mod video_output;
#[path = "../../shared/src/video_stream.rs"]
mod video_stream;
#[cfg(windows)]
#[path = "../../shared/src/video_upscale.rs"]
mod video_upscale;
#[cfg(windows)]
#[path = "../../shared/src/video_windows.rs"]
mod video_windows;
#[path = "../../shared/src/viewport.rs"]
mod viewport;
#[cfg(windows)]
mod wake_lock;
#[cfg(windows)]
mod window;
fn main() {
    #[cfg(windows)]
    native_core::main();
    #[cfg(not(windows))]
    eprintln!("EvoParseq currently requires Windows.");
}

mod gamepad;
#[cfg(windows)]
mod gamepad_windows;

mod desktop_input;
#[cfg(test)]
mod input_handoff;

#[cfg(test)]
#[path = "../../ci-tests/video_reference.rs"]
mod video_reference;
