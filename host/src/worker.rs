//! Media process entry point. The network/capture/input path is unchanged;
//! control telemetry uses a small blocking reporter outside its async runtime.
use super::{
    controller::{Request, WorkerReport},
    platform::{self, wide, Handle},
};
use anyhow::{ensure, Result};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use windows_sys::Win32::{Foundation::*, Storage::FileSystem::SYNCHRONIZE, System::Threading::*};
pub fn run(event: &str) -> Result<()> {
    super::lifecycle::validate_event_name(event)?;
    ensure!(
        super::ipc::current_sid()? == "S-1-5-18",
        "Media worker requires the LocalSystem service"
    );
    let stop = Handle::new(unsafe {
        OpenEventW(SYNCHRONIZE | EVENT_MODIFY_STATE, 0, wide(event).as_ptr())
    })?;
    let profile = platform::system_profile()?;
    // Diagnostics are opt-in and must never prevent an otherwise valid session.
    let mut diagnostics = super::diagnostics::start(&profile, super::diagnostics::Role::Media)
        .unwrap_or_else(|_| {
            eprintln!("Host diagnostic file is unavailable; continuing without diagnostics");
            None
        });
    let settings = profile
        .load()?
        .ok_or_else(|| anyhow::anyhow!("Host has not been paired"))?;
    let (policy, spectator) =
        tokio::sync::watch::channel(profile.spectator().try_exists().unwrap_or(true));
    let status = Arc::new(
        evoparseq_core::host_status::HostStatus::with_mapping_permission(
            profile.mapping_permission(),
        )
        .with_spectator(spectator),
    );
    let notify = Arc::new(tokio::sync::Notify::new());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let done = Arc::new(AtomicBool::new(false));
    let finished = done.clone();
    let (observed, signal, name) = (status.clone(), notify.clone(), event.to_owned());
    let reporting = std::thread::Builder::new()
        .name("host-observation".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let event = unsafe { OpenEventW(SYNCHRONIZE, 0, wide(name).as_ptr()) };
            let Ok(event) = Handle::new(event) else {
                signal.notify_one();
                return;
            };
            while !finished.load(Ordering::Acquire) {
                super::diagnostics::refresh(
                    &profile,
                    super::diagnostics::Role::Media,
                    &mut diagnostics,
                );
                // Use the existing observation thread. A permission read error must fail closed.
                let restricted = profile.spectator().try_exists().unwrap_or(true);
                if *policy.borrow() != restricted {
                    policy.send_replace(restricted);
                }
                let snapshot = observed.snapshot();
                let _ = super::ipc::call(
                    &Request::Report {
                        report: WorkerReport {
                            pid: std::process::id(),
                            signaling: snapshot.signaling,
                            session_active: snapshot.session_active,
                        },
                    },
                    Duration::from_millis(150),
                );
                if unsafe { WaitForSingleObject(event.0, 1000) } != WAIT_TIMEOUT {
                    signal.notify_one();
                    break;
                }
            }
        })?;
    struct Reporter {
        stop: Handle,
        done: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for Reporter {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Release);
            unsafe {
                SetEvent(self.stop.0);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
    let reporter = Reporter {
        stop,
        done,
        thread: Some(reporting),
    };
    let result = runtime.block_on(evoparseq_core::session::serve_monitored(
        &settings,
        async {
            notify.notified().await;
            Ok(())
        },
        status,
    ));
    drop(reporter);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn worker_rejects_external_stop_names_and_unprivileged_direct_start() {
        for event in ["", "Local\\event", "Global\\other"] {
            assert!(run(event).is_err());
        }
        if super::super::ipc::current_sid().unwrap() != "S-1-5-18" {
            let event = format!(
                r"Global\EvoParseq.Host.Stop.{}",
                evoparseq_core::signaling::session_id().unwrap()
            );
            assert!(run(&event).is_err());
        }
    }
}
