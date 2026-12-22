//! Platform and transport regression tests for retained adapters. No desktop runtime.
#[path = "../../src-native/src/about.rs"]
mod about;
#[path = "../../src-native/src/native_core/account.rs"]
pub(crate) mod account;
#[path = "../../src-native/src/native_core/signaling.rs"]
mod account_signaling;
#[path = "../../src-native/src/app_style.rs"]
mod app_style;
#[path = "../../src-native/src/attempt.rs"]
pub mod attempt;
mod audio_device;
#[path = "../../shared/src/audio_layout.rs"]
pub mod audio_layout;
mod audio_pipewire;
#[path = "../../shared/src/audio_recovery.rs"]
mod audio_recovery;
#[path = "../../shared/src/audio_stream.rs"]
pub mod audio_stream;
#[path = "../../shared/src/codec_initialization.rs"]
pub mod codec_initialization;
mod connection;
#[path = "../../src-native/src/connection_settings.rs"]
mod connection_settings;
#[path = "../../src-native/src/native_core/display_timing.rs"]
mod display_timing;
#[path = "../../src-native/src/native_core/host_displays.rs"]
mod host_displays;
#[path = "../../src-native/src/native_core/host_video.rs"]
mod host_video;
#[path = "../../src-native/src/lowlat_ingress.rs"]
mod lowlat_ingress;
#[path = "../../src-native/src/bud_routes.rs"]
mod lowlat_routes;
#[path = "../../src-native/src/network_settings.rs"]
mod network_settings;
#[path = "../../shared/src/connection_settings.rs"]
pub mod presentation_settings;
#[path = "../../src-native/src/native_core/profile.rs"]
pub(crate) mod profile;
#[path = "../../src-native/src/release_flatpak.rs"]
mod release_flatpak;
#[path = "../../src-native/src/release_http.rs"]
mod release_http;
mod resources_linux;
mod secure_storage;
#[path = "../../src-native/src/session_controls.rs"]
mod session_controls;
#[path = "../../src-native/src/session_preferences.rs"]
pub mod session_preferences;
mod settings_linux;
#[path = "../../src-native/src/native_core/sign_in.rs"]
pub(crate) mod sign_in;
#[path = "../../src-native/src/stats.rs"]
mod stats;
#[path = "../../src-native/src/stats_recent.rs"]
mod stats_recent;
#[path = "../../src-native/src/stats_view.rs"]
mod stats_view;
#[path = "../../src-native/src/stream_loading.rs"]
pub mod stream_loading;
mod telemetry;
#[path = "../../src-native/src/turn_configuration.rs"]
mod turn_configuration;
mod native_core {
    pub(crate) use crate::profile;
}
#[path = "../../src-native/src/clipboard_sync.rs"]
mod clipboard_sync;
#[path = "../../src-native/src/control.rs"]
pub mod control;
#[path = "../../shared/src/cursor_pixels.rs"]
mod cursor_pixels;
mod cursor_theme;
#[path = "../../src-native/src/desktop_input.rs"]
pub mod desktop_input;
mod display_routes;
#[path = "../../src-native/src/display_stream.rs"]
mod display_stream;
#[path = "../../shared/src/event_log.rs"]
mod event_log;
#[path = "../../shared/src/frame_timing.rs"]
pub mod frame_timing;
#[path = "../../src-native/src/gamepad.rs"]
pub mod gamepad;
mod gamepad_linux;
impl gamepad::polling::Devices for gamepad_linux::Devices {
    fn read(&mut self, index: u32) -> Option<gamepad::State> {
        self.read(index)
    }
}
impl gamepad::Motors for gamepad_linux::Devices {
    fn rumble(&mut self, id: i32, low: u8, high: u8) {
        self.rumble(id, low, high);
    }
}
#[path = "../../src-native/src/hid_policy.rs"]
mod hid_policy;
#[path = "../../src-native/src/input_handoff.rs"]
pub mod input_handoff;
#[path = "../../src-native/src/input_state.rs"]
mod input_state;
#[path = "../../src-native/src/interop_client.rs"]
mod interop_client;
mod interop_linux;
#[path = "../../src-native/src/interop_session.rs"]
pub(crate) mod interop_session;
#[path = "../../src-native/src/media_ingress.rs"]
pub mod media_ingress;
#[path = "../../src-native/src/native_wire.rs"]
pub mod native_wire;
#[cfg(test)]
mod network_tests;
#[path = "../../src-native/src/native_core/picker.rs"]
mod picker;
mod playback;
#[path = "../../src-native/src/rtc_configuration.rs"]
pub mod rtc_configuration;
#[path = "../../src-native/src/signaling.rs"]
pub mod signaling;
#[path = "../../src-native/src/transport.rs"]
pub mod transport;
#[path = "../../shared/src/video_format.rs"]
pub mod video_format;
mod video_layout;
#[path = "../../shared/src/video_output.rs"]
pub mod video_output;
mod video_planes;
mod video_probe;
mod video_profile;
#[path = "../../src-native/src/video_stream.rs"]
pub mod video_stream;
mod video_vulkan;
#[path = "../../shared/src/viewport.rs"]
pub mod viewport;
mod wayland_drag;
mod wayland_keys;

use std::sync::Arc;
impl video_vulkan::Backlog for playback::Playback {
    fn has_queued_video(&self) -> bool {
        playback::Playback::has_queued_video(self)
    }
    fn defer_gpu(&self, ready: impl Fn() -> bool + Send + Sync + 'static) {
        playback::Playback::defer_gpu(self, ready);
    }
}

#[cfg(test)]
#[path = "../../ci-tests/video_reference.rs"]
pub mod linux_video_reference;

#[cfg(test)]
mod backend_boundary_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn linux_gpu_backlog_adapter_keeps_one_wakeup_until_the_submission_is_ready() {
        let playback = playback::Playback::new(Default::default());
        assert!(!video_vulkan::Backlog::has_queued_video(playback.as_ref()));
        let bytes = [0, 0, 1, 0x65, 0x80];
        let info = video_stream::Inspector::default().receive(&bytes).unwrap();
        assert!(playback.submit_packet(&bytes, info).unwrap());
        assert!(video_vulkan::Backlog::has_queued_video(playback.as_ref()));
        let ready = Arc::new(AtomicBool::new(false));
        let called = Arc::new(AtomicUsize::new(0));
        let signal = ready.clone();
        let observed = called.clone();
        video_vulkan::Backlog::defer_gpu(playback.as_ref(), move || {
            observed.fetch_add(1, Ordering::Relaxed);
            signal.load(Ordering::Acquire)
        });
        video_vulkan::Backlog::defer_gpu(playback.as_ref(), || {
            panic!("A pending submission must retain its original wakeup")
        });
        playback.poll_gpu();
        assert_eq!(called.load(Ordering::Relaxed), 1);
        ready.store(true, Ordering::Release);
        playback.poll_gpu();
        assert_eq!(called.load(Ordering::Relaxed), 2);
        playback.poll_gpu();
        assert_eq!(called.load(Ordering::Relaxed), 2);
        playback.stop();
    }
}
