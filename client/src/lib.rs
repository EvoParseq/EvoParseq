//! EvoParseq's native client. UI and platform operations remain adapters;
//! this crate does not link the legacy streaming/authentication runtimes.
#[cfg(windows)]
pub mod branding;
#[path = "../../src-native/src/cloudflare_api.rs"]
mod cloudflare_api;
#[path = "../../src-native/src/codec_initialization.rs"]
pub mod codec_initialization;
pub use evoparseq_host::connection_settings;
pub mod desktop;
#[path = "../../src-native/src/event_log.rs"]
pub mod event_log;
#[path = "../../src-native/src/frame_timing.rs"]
pub mod frame_timing;
#[cfg(windows)]
#[path = "../../src-native/src/gpu_windows.rs"]
pub mod gpu_windows;
#[cfg(windows)]
pub mod gui;
#[cfg(windows)]
#[path = "../../src-native/src/media_scheduling.rs"]
pub mod media_scheduling;
pub mod model;
pub mod network;
#[cfg(windows)]
#[path = "../../src-native/src/nvidia_vsr.rs"]
pub mod nvidia_vsr;
pub mod presentation;
#[cfg(windows)]
pub mod session;
#[path = "../../src-native/src/video_color.rs"]
pub mod video_color;
#[path = "../../src-native/src/video_output.rs"]
pub mod video_output;
#[path = "../../src-native/src/video_stream.rs"]
pub mod video_stream;
#[cfg(windows)]
#[path = "../../src-native/src/video_surface_windows.rs"]
pub mod video_surface_windows;
#[cfg(windows)]
#[path = "../../src-native/src/video_upscale.rs"]
pub mod video_upscale;
#[cfg(windows)]
#[path = "../../src-native/src/video_windows.rs"]
pub mod video_windows;
#[path = "../../src-native/src/viewport.rs"]
pub mod viewport;
#[cfg(windows)]
pub use gui::video_window as window;
#[path = "../../src-native/src/native_core/experimental_log.rs"]
pub mod experimental_log;
