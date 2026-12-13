//! Independent experimental host. No dependency on the existing client runtime.
#[cfg(windows)]
mod aac;
#[cfg(all(windows, feature = "native-encoders"))]
mod amf;
pub mod audio;
pub mod candidate_exchange;
#[cfg(windows)]
pub mod clock;
pub mod config;
pub mod congestion;
#[path = "../../src-native/src/presentation_settings.rs"]
pub mod connection_settings;
pub mod control;
pub mod cursor;
#[cfg(all(windows, feature = "devices"))]
mod devices;
pub mod diagnostics;
#[cfg(all(test, windows, feature = "native-encoders"))]
mod encoder_test;
#[cfg(windows)]
#[path = "../../src-native/src/gpu_windows.rs"]
pub mod gpu_windows;
pub mod h264;
#[cfg(windows)]
pub mod identity;
pub mod media;
pub mod negotiation;
#[cfg(all(windows, feature = "nvenc"))]
mod nvenc;
pub mod protocol;
#[cfg(all(windows, feature = "native-encoders"))]
mod quicksync;
pub mod recovery;
mod relay_policy;
pub mod repair;
pub mod route;
pub mod secure;
#[cfg(windows)]
mod services;
#[cfg(windows)]
pub mod session;
pub mod signaling;
#[cfg(windows)]
pub mod sound;
pub mod transport;
#[cfg(windows)]
pub mod windows;
