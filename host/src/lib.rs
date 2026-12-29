//! Windows host service and ordinary-user controller. Private modules keep the
//! local controller protocol and SYSTEM process launch surface out of the client.
#[cfg(windows)]
mod controller;
#[cfg(windows)]
mod firewall;
#[cfg(windows)]
mod ipc;
#[cfg(windows)]
mod lifecycle;
#[cfg(windows)]
mod platform;
#[cfg(windows)]
mod process;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod worker;
#[cfg(windows)]
pub use service::{
    dispatch as run_service, install as install_service, uninstall as uninstall_service,
};
#[cfg(windows)]
pub use tray::run as run_tray;
#[cfg(windows)]
pub use worker::run as run_worker;

#[cfg(windows)]
#[path = "../../shared/src/connection_log.rs"]
mod connection_log;
#[cfg(windows)]
mod diagnostics;
#[cfg(windows)]
mod export;
#[cfg(windows)]
pub use export::send_logs;
#[cfg(windows)]
#[path = "../../shared/src/event_log.rs"]
mod event_log;
#[cfg(windows)]
#[path = "../../shared/src/log_export.rs"]
pub mod log_export;
#[cfg(windows)]
pub use diagnostics::configure as configure_diagnostics;

#[cfg(windows)]
mod drivers;
#[cfg(windows)]
mod installer;
#[cfg(windows)]
pub use installer::run as installer_action;
