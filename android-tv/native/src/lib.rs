//! TV platform adapters reuse the Windows client's account and transport sources.
#![warn(unused_crate_dependencies)]
#[path = "../../../src-native/src/native_core/account.rs"]
pub mod account;
#[path = "../../../src-native/src/native_core/signaling.rs"]
pub mod account_signaling;
#[path = "../../../src-native/src/attempt.rs"]
pub mod attempt;
#[path = "../../../src-native/src/audio_layout.rs"]
pub mod audio_layout;
mod audio_preferences;
#[cfg(any(target_os = "android", test))]
#[path = "../../../src-native/src/audio_recovery.rs"]
mod audio_recovery;
#[path = "../../../src-native/src/audio_stream.rs"]
pub mod audio_stream;
#[path = "../../../shared/src/codec_initialization.rs"]
pub mod codec_initialization;
#[path = "../../../src-native/src/control.rs"]
pub mod control;
#[cfg(any(target_os = "android", test))]
mod decode_state;
#[path = "../../../shared/src/event_log.rs"]
mod event_log;
#[path = "../../../shared/src/frame_timing.rs"]
pub mod frame_timing;
#[path = "../../../src-native/src/native_core/host_video.rs"]
pub mod host_video;
#[path = "../../../src-native/src/lowlat_ingress.rs"]
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub mod lowlat_ingress;
#[path = "../../../src-native/src/media_ingress.rs"]
pub mod media_ingress;
#[path = "../../../src-native/src/native_wire.rs"]
pub mod native_wire;
pub mod preferences;
#[path = "../../../src-native/src/rtc_configuration.rs"]
pub mod rtc_configuration;
#[path = "../../../src-native/src/session_preferences.rs"]
pub mod session_preferences;
#[path = "../../../src-native/src/signaling.rs"]
pub mod signaling;
#[path = "../../../src-native/src/stream_loading.rs"]
pub mod stream_loading;
#[path = "../../../src-native/src/transport.rs"]
pub mod transport;
#[path = "../../../shared/src/video_output.rs"]
pub mod video_output;
#[path = "../../../shared/src/video_stream.rs"]
pub mod video_stream;

#[cfg(target_os = "android")]
mod audio_android;
#[cfg(target_os = "android")]
mod interop_android;
#[cfg(target_os = "android")]
// Android reuses the cross-platform Phaze adapter, whose optional HID builder
// is currently selected by the Linux UI only. Keep the adapter unchanged.
#[allow(dead_code)]
#[path = "../../../src-native/src/interop_client.rs"]
mod interop_client;
#[cfg(target_os = "android")]
#[path = "../../../src-native/src/interop_session.rs"]
pub mod interop_session;
#[cfg(target_os = "android")]
mod stream;
#[cfg(target_os = "android")]
mod transport_android;
#[cfg(target_os = "android")]
pub mod video_android;

#[cfg(target_os = "android")]
mod android;

pub mod local_setup;
#[cfg(target_os = "android")]
#[path = "../../../src-native/src/bud_routes.rs"]
mod lowlat_routes;
pub mod network;
pub mod overlay;
#[path = "../../../src-native/src/turn_configuration.rs"]
mod turn_configuration;

#[path = "../../../src-native/src/gamepad.rs"]
pub mod gamepad;
#[cfg(target_os = "android")]
mod gamepad_android;

#[path = "../../../src-native/src/desktop_input.rs"]
pub mod desktop_input;
#[path = "../../../src-native/src/input.rs"]
pub mod input;
#[cfg(any(target_os = "android", test))]
#[path = "../../../src-native/src/input_handoff.rs"]
pub mod input_handoff;
pub mod keyboard;
#[path = "../../../shared/src/viewport.rs"]
pub mod viewport;

#[path = "../../../src-native/src/release_apk.rs"]
pub mod release_apk;

#[path = "../../../src-native/src/release_http.rs"]
mod release_http;

#[cfg(test)]
#[path = "../../../ci-tests/video_reference.rs"]
pub mod video_reference;
