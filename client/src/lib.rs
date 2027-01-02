//! EvoParseq's native client. UI and platform operations remain adapters;
//! this crate does not link the legacy streaming/authentication runtimes.
#[cfg(windows)]
mod amf_decode;
#[cfg(windows)]
pub mod branding;
#[path = "../../shared/src/cloudflare_api.rs"]
mod cloudflare_api;
#[path = "../../shared/src/codec_initialization.rs"]
pub mod codec_initialization;
#[cfg(windows)]
mod direct_output;
#[cfg(windows)]
pub mod hevc_compute;
#[cfg(windows)]
mod vpl_decode;
pub use evoparseq_core::connection_settings;
#[cfg(windows)]
mod controller;
pub mod decoder_diagnostics;
pub mod desktop;
#[cfg(windows)]
pub mod encoded;
#[path = "../../shared/src/event_log.rs"]
pub mod event_log;
#[path = "../../shared/src/frame_timing.rs"]
pub mod frame_timing;
#[cfg(windows)]
#[path = "../../shared/src/gpu_windows.rs"]
pub mod gpu_windows;
#[cfg(windows)]
pub mod gui;
#[cfg(windows)]
mod loading_windows;
#[path = "../../shared/src/log_export.rs"]
pub mod log_export;
pub mod logging;
#[cfg(windows)]
#[path = "../../shared/src/media_scheduling.rs"]
pub mod media_scheduling;
pub mod model;
pub mod network;
#[cfg(windows)]
#[path = "../../shared/src/nvidia_vsr.rs"]
pub mod nvidia_vsr;
pub mod presentation;
#[cfg(windows)]
pub mod session;
#[cfg(windows)]
mod startup_logo;
#[path = "../../shared/src/stream_loading.rs"]
pub mod stream_loading;
#[path = "../../shared/src/video_color.rs"]
pub mod video_color;
#[path = "../../shared/src/video_output.rs"]
pub mod video_output;
#[path = "../../shared/src/video_rates.rs"]
pub mod video_rates;
#[path = "../../shared/src/video_stream.rs"]
pub mod video_stream;
#[cfg(windows)]
#[path = "../../shared/src/video_surface_windows.rs"]
pub mod video_surface_windows;
#[cfg(windows)]
#[path = "../../shared/src/video_upscale.rs"]
pub mod video_upscale;
#[cfg(windows)]
#[path = "../../shared/src/video_windows.rs"]
pub mod video_windows;
#[path = "../../shared/src/viewport.rs"]
pub mod viewport;
#[cfg(windows)]
pub use gui::video_window as window;
#[path = "../../shared/src/connection_log.rs"]
pub mod experimental_log;

pub mod session_controls;

#[cfg(windows)]
mod rtx;
#[cfg(windows)]
mod rtx_install;
