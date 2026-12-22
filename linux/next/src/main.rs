//! Iced desktop and native Vulkan presentation for the paired Linux client.
pub use evoparseq_client::*;
mod clipboard;
#[path = "../../../client/src/controller.rs"]
mod controller;
#[path = "../../../client/src/encoded.rs"]
mod encoded;
#[path = "../../../shared/src/gamepad_device.rs"]
pub mod gamepad;
#[path = "../../src/gamepad_linux.rs"]
mod gamepad_linux;
#[path = "../../../client/src/gui/mod.rs"]
mod gui;
mod identity;
#[path = "../../src/secure_storage.rs"]
mod secure_storage;
mod sound;
mod stream;
#[path = "../../../shared/src/video_format.rs"]
pub mod video_format;
#[path = "../../src/video_layout.rs"]
pub mod video_layout;
#[path = "../../src/video_planes.rs"]
pub mod video_planes;
#[path = "../../src/video_profile.rs"]
pub mod video_profile;
#[path = "../../src/video_vulkan/mod.rs"]
pub mod video_vulkan;
#[path = "../../src/wayland_keys.rs"]
mod wayland_keys;

fn main() {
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
