//! Iced owns every application widget. Native adapters own session surfaces and platform integration.
mod app;
#[cfg(windows)]
mod caption;
#[cfg(windows)]
pub(crate) use caption::startup_colors;
mod icons;
#[cfg(windows)]
mod input_capture;
#[cfg(windows)]
mod platform;
#[cfg(target_os = "linux")]
#[path = "../../../linux/src/platform.rs"]
pub(crate) mod platform;
mod regions;
mod style;
#[cfg(windows)]
pub mod video_window;
mod view;
pub use app::run;
pub fn show_error(message: &str) {
    platform::fatal(message);
}
#[cfg(all(windows, any(test, feature = "ui-preview")))]
pub mod preview;
