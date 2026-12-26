//! Iced desktop and native Vulkan presentation for the paired Linux client.
pub use evoparseq_client::*;
mod bgscan;
mod clipboard;
#[path = "../../client/src/controller.rs"]
mod controller;
#[path = "../../client/src/encoded.rs"]
mod encoded;
#[path = "../../shared/src/gamepad_device.rs"]
pub mod gamepad;
mod gamepad_linux;
#[path = "../../client/src/gui/mod.rs"]
mod gui;
mod identity;
mod process_load;
mod secure_storage;
mod sound;
mod stream;
mod stream_layout;
#[path = "../../shared/src/video_format.rs"]
pub mod video_format;
pub mod video_layout;
pub mod video_planes;
pub mod video_profile;
pub mod video_vulkan;
mod wayland_keys;

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(bgscan::COMMAND)) {
        if let Err(e) = bgscan::helper() {
            std::process::exit(if e.is::<bgscan::RestoreFailed>() {
                bgscan::RESTORE_ERROR
            } else {
                1
            });
        }
        return;
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--version")) {
        println!(
            "EvoParseq {} / EvoParseq protocol",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }
    if let Err(error) = gui::run() {
        gui::show_error(&error.to_string());
        std::process::exit(1);
    }
}
