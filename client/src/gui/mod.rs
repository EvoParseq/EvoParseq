//! Iced owns every application widget. Native code only adapts Windows media.
mod app;
mod caption;
pub(crate) use caption::startup_colors;
mod icons;
mod input_capture;
mod platform;
mod style;
pub mod video_window;
mod view;
pub use app::run;
pub fn show_error(message: &str) {
    platform::fatal(message);
}
#[cfg(any(test, feature = "ui-preview"))]
pub mod preview;
