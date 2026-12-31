//! SCM broker. No UI, capture, input or private-key export in Session 0.
use super::{
    controller::{read_limited, Policy, Reply, Request, WorkerReport},
    ipc,
    lifecycle::Profile,
    platform::{self, check, wide, Handle},
    process::Child,
};
use anyhow::{ensure, Result};
use evoparseq_core::host_status::Signaling;
use std::{
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::*,
    Storage::FileSystem::{DELETE, WRITE_DAC},
    System::{RemoteDesktop::WTSGetActiveConsoleSessionId, Services::*, Threading::*},
};
static WAKE: Mutex<Option<usize>> = Mutex::new(None);
static STOP: AtomicBool = AtomicBool::new(false);
struct Scm(SC_HANDLE);
impl Scm {
    fn new(raw: SC_HANDLE) -> Result<Self> {
        ensure!(
            !raw.is_null(),
            "Windows service API: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self(raw))
    }
}
impl Drop for Scm {
    fn drop(&mut self) {
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}
// Keep a failed installation retryable without deleting pairing data.
struct PendingService<'a>(&'a Scm, bool);
impl Drop for PendingService<'_> {
    fn drop(&mut self) {
        if self.1 && unsafe { DeleteService(self.0 .0) } == 0 {
            eprintln!("Cannot roll back incomplete host service installation");
        }
    }
}
fn manager(access: u32) -> Result<Scm> {
    Scm::new(unsafe { OpenSCManagerW(null(), null(), access) })
}
fn open(access: u32) -> Result<Scm> {
    let manager = manager(SC_MANAGER_CONNECT)?;
    Scm::new(unsafe { OpenServiceW(manager.0, wide(platform::SERVICE).as_ptr(), access) })
}
pub(crate) fn installed() -> Result<bool> {
    installed_named(platform::SERVICE)
}
// Only the documented service-not-found result establishes absence.
// Access errors stay unknown; a stopped service still exists.
fn installed_named(name: &str) -> Result<bool> {
    let manager = manager(SC_MANAGER_CONNECT)?;
    let service_name = wide(name);
    let raw = unsafe { OpenServiceW(manager.0, service_name.as_ptr(), SERVICE_QUERY_STATUS) };
    if raw.is_null() {
        let error = unsafe { GetLastError() };
        ensure!(
            error == ERROR_SERVICE_DOES_NOT_EXIST,
            "Cannot determine host service installation state ({error})"
        );
        return Ok(false);
    }
    let _service = Scm::new(raw)?;
    Ok(true)
}
fn status(handle: SC_HANDLE) -> Result<SERVICE_STATUS_PROCESS> {
    unsafe {
        let mut value = SERVICE_STATUS_PROCESS::default();
        let mut size = 0;
        check(QueryServiceStatusEx(
            handle,
            SC_STATUS_PROCESS_INFO,
            (&mut value as *mut SERVICE_STATUS_PROCESS).cast(),
            std::mem::size_of_val(&value) as u32,
            &mut size,
        ))?;
        Ok(value)
    }
}
pub fn pid() -> Result<u32> {
    let service = open(SERVICE_QUERY_STATUS)?;
    let status = status(service.0)?;
    ensure!(
        status.dwCurrentState == SERVICE_RUNNING && status.dwProcessId != 0,
        "Host service is not running"
    );
    Ok(status.dwProcessId)
}
pub fn start() -> Result<()> {
    let service = open(SERVICE_START)?;
    if unsafe { StartServiceW(service.0, 0, null()) } == 0 {
        ensure!(
            unsafe { GetLastError() } == ERROR_SERVICE_ALREADY_RUNNING,
            "Cannot start host service: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}
pub fn startup() -> Result<bool> {
    startup_for(&open(SERVICE_QUERY_CONFIG)?)
}
fn startup_for(service: &Scm) -> Result<bool> {
    unsafe {
        let mut size = 0;
        let _ = QueryServiceConfigW(service.0, null_mut(), 0, &mut size);
        ensure!(
            size > 0 && size <= 64 * 1024,
            "Invalid service configuration size"
        );
        let mut data = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        let config = data.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        check(QueryServiceConfigW(service.0, config, size, &mut size))?;
        Ok((*config).dwStartType == SERVICE_AUTO_START)
    }
}
fn set_startup(automatic: bool) -> Result<()> {
    set_startup_for(&open(SERVICE_CHANGE_CONFIG)?, automatic)
}
fn set_startup_for(service: &Scm, automatic: bool) -> Result<()> {
    check(unsafe {
        ChangeServiceConfigW(
            service.0,
            SERVICE_NO_CHANGE,
            if automatic {
                SERVICE_AUTO_START
            } else {
                SERVICE_DEMAND_START
            },
            SERVICE_NO_CHANGE,
            null(),
            null(),
            null_mut(),
            null(),
            null(),
            null(),
            null(),
        )
    })
}
/// Validate the exact service image before an MSI adopts a previous manual install.
pub(crate) fn installer_startup() -> Result<Option<bool>> {
    let manager = manager(SC_MANAGER_CONNECT)?;
    let raw = unsafe {
        OpenServiceW(
            manager.0,
            wide(platform::SERVICE).as_ptr(),
            SERVICE_QUERY_CONFIG,
        )
    };
    if raw.is_null() {
        ensure!(
            unsafe { GetLastError() } == ERROR_SERVICE_DOES_NOT_EXIST,
            "Cannot inspect installed host service"
        );
        return Ok(None);
    }
    let service = Scm::new(raw)?;
    unsafe {
        let mut size = 0;
        let _ = QueryServiceConfigW(service.0, null_mut(), 0, &mut size);
        ensure!(
            size > 0 && size <= 64 * 1024,
            "Invalid service configuration size"
        );
        let mut data = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        let config = data.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        check(QueryServiceConfigW(service.0, config, size, &mut size))?;
        let expected = wide(format!(
            "\"{}\" service",
            platform::installed_executable()?.display()
        ));
        let actual = (*config).lpBinaryPathName;
        ensure!(!actual.is_null(), "Missing host service image");
        // The API string is within its returned allocation; compare a bounded slice.
        let base = data.as_ptr() as usize;
        let address = actual as usize;
        let end = base + size as usize;
        ensure!(
            address >= base && address < end && expected.len() <= (end - address) / 2,
            "Invalid host service image buffer"
        );
        ensure!(
            String::from_utf16_lossy(std::slice::from_raw_parts(actual, expected.len()))
                .eq_ignore_ascii_case(&String::from_utf16_lossy(&expected)),
            "Existing service does not use the protected EvoParseq executable"
        );
        Ok(Some((*config).dwStartType == SERVICE_AUTO_START))
    }
}
pub(crate) fn installer_running() -> Result<bool> {
    Ok(status(open(SERVICE_QUERY_STATUS)?.0)?.dwCurrentState == SERVICE_RUNNING)
}
pub(crate) fn installer_configure(owner: &str, automatic: bool) -> Result<()> {
    ipc::validate_owner(owner)?;
    ensure!(
        installer_startup()?.is_some(),
        "MSI did not register the host service"
    );
    let service = open(WRITE_DAC | SERVICE_CHANGE_CONFIG)?;
    let security =
        platform::Descriptor::new(&format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x15;;;{owner})"))?;
    check(unsafe { SetServiceObjectSecurity(service.0, DACL_SECURITY_INFORMATION, security.0) })?;
    set_startup_for(&service, automatic)
}
pub fn install(owner: Option<&str>, automatic: bool) -> Result<()> {
    unsafe {
        let owner = owner.map_or_else(ipc::current_sid, |sid| Ok(sid.to_string()))?;
        ipc::validate_owner(&owner)?;
        let manager = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
        let previous = OpenServiceW(
            manager.0,
            wide(platform::SERVICE).as_ptr(),
            SERVICE_QUERY_STATUS,
        );
        if !previous.is_null() {
            drop(Scm(previous));
            anyhow::bail!("Host service already installed; uninstall it before replacing the bundle (pairing data is retained)");
        }
        ensure!(
            GetLastError() == ERROR_SERVICE_DOES_NOT_EXIST,
            "Cannot inspect host service: {}",
            std::io::Error::last_os_error()
        );
        let executable = platform::install_binaries()?;
        let profile = platform::system_profile()?;
        let _private = platform::protected_directory(&profile.root, platform::PRIVATE_ACL)?;
        platform::atomic_json(
            &profile.root.join("control.json"),
            &Policy {
                version: 1,
                owner: owner.clone(),
                connect: true,
            },
        )?;
        let image = format!(
            "\"{}\" service",
            executable
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("Invalid service path"))?
        );
        let firewall = super::firewall::Installation::new(&executable)?;
        let service = Scm::new(CreateServiceW(
            manager.0,
            wide(platform::SERVICE).as_ptr(),
            wide("EvoParseq Host").as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            if automatic {
                SERVICE_AUTO_START
            } else {
                SERVICE_DEMAND_START
            },
            SERVICE_ERROR_NORMAL,
            wide(image).as_ptr(),
            null(),
            null_mut(),
            null(),
            null(),
            null(),
        ))?;
        let mut pending = PendingService(&service, true);
        // The owner may query/start this service. Configuration/stop remains broker
        // controlled; only SYSTEM/admin can replace the binary or service account.
        let security =
            platform::Descriptor::new(&format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x15;;;{owner})"))?;
        check(SetServiceObjectSecurity(
            service.0,
            DACL_SECURITY_INFORMATION,
            security.0,
        ))?;
        let description =
            wide("EvoParseq private Nostr signaling and authenticated console-session media host.");
        let mut description = SERVICE_DESCRIPTIONW {
            lpDescription: description.as_ptr().cast_mut(),
        };
        check(ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_DESCRIPTION,
            (&mut description as *mut SERVICE_DESCRIPTIONW).cast(),
        ))?;
        check(StartServiceW(service.0, 0, null()))?;
        pending.1 = false;
        firewall.commit();
        Ok(())
    }
}
pub fn uninstall() -> Result<()> {
    unsafe {
        let service = open(SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE)?;
        if status(service.0)?.dwCurrentState != SERVICE_STOPPED {
            let mut current = SERVICE_STATUS::default();
            if ControlService(service.0, SERVICE_CONTROL_STOP, &mut current) == 0 {
                ensure!(
                    GetLastError() == ERROR_SERVICE_NOT_ACTIVE,
                    "Cannot stop host service: {}",
                    std::io::Error::last_os_error()
                );
            }
            let deadline = Instant::now() + Duration::from_secs(30);
            while status(service.0)?.dwCurrentState != SERVICE_STOPPED {
                ensure!(
                    Instant::now() < deadline,
                    "Host service did not stop; installation and keys were retained"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        super::firewall::uninstall(&platform::installed_executable()?)?;
        check(DeleteService(service.0))?;
        Ok(())
    }
}
pub fn dispatch() -> Result<()> {
    let mut name = wide(platform::SERVICE);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    check(unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) })
}
unsafe extern "system" fn control(
    code: u32,
    _kind: u32,
    _data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => STOP.store(true, Ordering::Release),
        SERVICE_CONTROL_SESSIONCHANGE | SERVICE_CONTROL_INTERROGATE => {}
        _ => return ERROR_CALL_NOT_IMPLEMENTED,
    }
    // Serialize the short SetEvent operation with clearing the borrowed handle.
    // The broker never holds this lock while waiting for a worker or controller.
    let wake = WAKE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(wake) = *wake {
        let _ = SetEvent(wake as HANDLE);
    }
    ERROR_SUCCESS
}
fn report(handle: SERVICE_STATUS_HANDLE, state: u32, error: u32) -> Result<()> {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        },
        dwWin32ExitCode: error,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: if state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING {
            1
        } else {
            0
        },
        dwWaitHint: if state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING {
            30_000
        } else {
            0
        },
    };
    check(unsafe { SetServiceStatus(handle, &status) })
}
unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let handle =
        RegisterServiceCtrlHandlerExW(wide(platform::SERVICE).as_ptr(), Some(control), null());
    if handle.is_null() {
        return;
    }
    let _ = report(handle, SERVICE_START_PENDING, ERROR_SUCCESS);
    let result = std::panic::catch_unwind(|| broker(handle));
    let error = if matches!(result, Ok(Ok(()))) {
        ERROR_SUCCESS
    } else {
        ERROR_GEN_FAILURE
    };
    *WAKE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    let _ = report(handle, SERVICE_STOPPED, error);
}
struct Shared {
    policy: Policy,
    revision: u64,
    worker: Option<u32>,
    public: String,
    peer: String,
    observation: Option<(WorkerReport, Instant)>,
}
fn reply(profile: &Profile, shared: &Shared) -> Reply {
    let observation = shared.observation.as_ref().filter(|(report, at)| {
        Some(report.pid) == shared.worker && at.elapsed() < Duration::from_secs(3)
    });
    let known = shared.worker.is_none() || observation.is_some();
    let signaling = observation.map_or(Signaling::Disconnected, |(report, _)| report.signaling);
    let active = observation.is_some_and(|(report, _)| report.session_active);
    Reply {
        product_version: evoparseq_core::updates::version().into(),
        version: 1,
        signaling,
        session_active: active,
        configured: !shared.peer.is_empty(),
        desired: shared.policy.connect,
        startup: startup().ok(),
        diagnostics: super::diagnostics::enabled(profile).ok(),
        spectator: profile.spectator().try_exists().ok(),
        port_mapping: profile.mapping_permission().try_exists().ok(),
        known,
        public_key: shared.public.clone(),
        peer: shared.peer.clone(),
        error: None,
    }
}
fn request(
    profile: &Profile,
    state: &Mutex<Shared>,
    wake: usize,
    client: ipc::Client,
    request: Request,
) -> Reply {
    let wake_needed = !matches!(
        &request,
        Request::Status {} | Request::Report { .. } | Request::Autostart { .. }
    );
    let mut shared = state.lock().unwrap();
    let result: Result<()> = (|| {
        match request {
            Request::Report { report } => {
                ensure!(
                    client.sid == "S-1-5-18"
                        && Some(client.pid) == shared.worker
                        && report.pid == client.pid,
                    "Worker observation is not from the supervised SYSTEM process"
                );
                shared.observation = Some((report, Instant::now()));
            }
            Request::Status {} => {}
            Request::PublicKey {} => {
                shared.public = profile.public_key()?;
            }
            Request::Pair { key } => {
                profile.pair(&key)?;
                shared.peer = profile.peer()?;
                shared.revision = shared.revision.saturating_add(1);
            }
            Request::Connect {} | Request::Reconnect {} => {
                let mut next = shared.policy.clone();
                next.connect = true;
                platform::atomic_json(&profile.root.join("control.json"), &next)?;
                shared.policy = next;
                shared.revision = shared.revision.saturating_add(1);
            }
            Request::Disconnect {} => {
                shared.policy.connect = false;
                shared.revision = shared.revision.saturating_add(1);
            }
            Request::Autostart { enabled } => set_startup(enabled)?,
            Request::Spectator { enabled } => {
                ensure!(
                    client.sid == shared.policy.owner,
                    "Only the host controller can change spectator mode"
                );
                super::diagnostics::set_marker(&profile.spectator(), enabled)?;
            }
            Request::PortMapping { enabled } => {
                ensure!(
                    client.sid == shared.policy.owner,
                    "Only the host controller can allow router mappings"
                );
                super::diagnostics::set_marker(&profile.mapping_permission(), enabled)?;
            }
            Request::Diagnostics { enabled } => {
                ensure!(
                    client.sid == shared.policy.owner,
                    "Only the host controller can change diagnostics"
                );
                super::diagnostics::set_enabled(profile, enabled)?;
            }
        }
        Ok(())
    })();
    let mut reply = reply(profile, &shared);
    if result.is_err() {
        reply.error = Some(
            "Host operation failed; verify pairing key, service permissions and protected data."
                .into(),
        );
    }
    if result.is_ok() && wake_needed {
        unsafe {
            SetEvent(wake as HANDLE);
        }
    }
    reply
}
// Join the controller before its borrowed wake handle can close, including
// unwinding paths. Dropping JoinHandle alone would detach a live pipe thread.
struct ControllerThread {
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Drop for ControllerThread {
    fn drop(&mut self) {
        *WAKE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.shutdown.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn broker(handle: SERVICE_STATUS_HANDLE) -> Result<()> {
    ensure!(
        ipc::current_sid()? == "S-1-5-18",
        "Host broker requires LocalSystem"
    );
    let executable = platform::installed_executable()?;
    ensure!(
        std::fs::canonicalize(std::env::current_exe()?)? == std::fs::canonicalize(&executable)?,
        "Service binary must run from its protected installation"
    );
    let profile = platform::system_profile()?;
    let _private = platform::protected_directory(&profile.root, platform::PRIVATE_ACL)?;
    let mut diagnostics = super::diagnostics::start(&profile, super::diagnostics::Role::Broker)
        .unwrap_or_else(|_| {
            eprintln!(
                "Host service diagnostic file is unavailable; continuing without diagnostics"
            );
            None
        });
    let policy: Policy = read_limited(&profile.root.join("control.json"))?;
    policy.validate()?;
    let public = profile.public_key().unwrap_or_default();
    let peer = profile.peer().unwrap_or_default();
    let state = Arc::new(Mutex::new(Shared {
        policy,
        revision: 0,
        worker: None,
        public,
        peer,
        observation: None,
    }));
    let wake = Handle::new(unsafe { CreateEventW(null(), 0, 0, null()) })?;
    STOP.store(false, Ordering::Release);
    let failed = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let (rpc_state, rpc_profile, rpc_failure, rpc_shutdown, rpc_wake) = (
        state.clone(),
        profile.clone(),
        failed.clone(),
        shutdown.clone(),
        wake.0 as usize,
    );
    let owner = state.lock().unwrap().policy.owner.clone();
    let rpc = std::thread::Builder::new()
        .name("host-control".into())
        .spawn(move || {
            if ipc::listen(&owner, rpc_shutdown, |client, command| {
                request(&rpc_profile, &rpc_state, rpc_wake, client, command)
            })
            .is_err()
            {
                rpc_failure.store(true, Ordering::Release);
                unsafe {
                    SetEvent(rpc_wake as HANDLE);
                }
            }
        })?;
    let rpc = ControllerThread {
        shutdown,
        thread: Some(rpc),
    };
    *WAKE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(wake.0 as usize);
    let result: Result<()> = (|| {
        report(handle, SERVICE_RUNNING, ERROR_SUCCESS)?;
        if let Some(folder) = executable.parent() {
            super::drivers::verify_after_restart(folder);
        }

        let tray_exe = executable.with_file_name("evoparseq-host-tray.exe");
        let mut worker: Option<Child> = None;
        let mut tray: Option<Child> = None;
        let mut last_revision = 0;
        let mut next_worker = Instant::now();
        let mut tray_session = None;
        let mut tray_epoch = None;
        loop {
            if STOP.load(Ordering::Acquire) {
                break;
            }
            ensure!(
                !failed.load(Ordering::Acquire),
                "Local controller failed; stopping broker and media"
            );
            super::diagnostics::refresh(
                &profile,
                super::diagnostics::Role::Broker,
                &mut diagnostics,
            );
            let session = unsafe { WTSGetActiveConsoleSessionId() };
            let valid = session != u32::MAX && session != 0;
            let shared = state.lock().unwrap();
            let desired =
                shared.policy.connect && !shared.peer.is_empty() && !shared.public.is_empty();
            let revision = shared.revision;
            let owner = shared.policy.owner.clone();
            drop(shared);
            let replace = worker.as_ref().is_some_and(|child| {
                !desired
                    || !valid
                    || child.session != session
                    || last_revision != revision
                    || !child.alive()
            });
            if replace {
                if let Some(child) = worker.as_ref() {
                    crate::event_log::record(
                        "INFO",
                        "worker_replaced",
                        serde_json::json!({
                            "desired":desired,"console_valid":valid,"session_changed":child.session!=session,
                            "policy_changed":last_revision!=revision,"exit_code":child.exit_code()
                        }),
                    );
                }
                state.lock().unwrap().worker = None;
                worker.take();
                next_worker = Instant::now()
                    + Duration::from_secs(if revision != last_revision || !desired {
                        0
                    } else {
                        5
                    });
            }
            if worker.is_none() && desired && valid && Instant::now() >= next_worker {
                next_worker = Instant::now() + Duration::from_secs(5);
                if let Ok(child) = super::process::system(session, &executable) {
                    state.lock().unwrap().worker = Some(child.pid);
                    last_revision = revision;
                    worker = Some(child);
                }
            }
            let user_epoch = if valid {
                super::process::user_epoch(session, &owner)
                    .ok()
                    .flatten()
                    .map(|epoch| (session, epoch))
            } else {
                None
            };
            if tray.as_ref().is_some_and(|child| {
                child.session != session || !child.alive() || tray_epoch != user_epoch
            }) {
                if tray.as_ref().and_then(Child::exit_code) == Some(0) {
                    tray_session = tray_epoch;
                } else {
                    tray_session = None;
                }
                tray.take();
                tray_epoch = None;
            }
            if tray.is_none() && user_epoch.is_some() && tray_session != user_epoch {
                if let Ok(Some(child)) = super::process::tray(session, &tray_exe, &owner) {
                    tray = Some(child);
                    tray_epoch = user_epoch;
                }
            }
            let _ = unsafe { WaitForSingleObject(wake.0, 2_000) };
        }
        report(handle, SERVICE_STOP_PENDING, ERROR_SUCCESS)?;
        state.lock().unwrap().worker = None;
        worker.take();
        tray.take();
        Ok(())
    })();
    drop(rpc);
    *WAKE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    result
}

#[cfg(test)]
mod observation_tests {
    use super::*;
    fn fixture() -> (Profile, Arc<Mutex<Shared>>, Handle) {
        let root = std::env::temp_dir().join(format!(
            "evo-service-control-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let profile = Profile { root };
        let policy = Policy {
            version: 1,
            owner: ipc::current_sid().unwrap(),
            connect: true,
        };
        let state = Arc::new(Mutex::new(Shared {
            policy,
            revision: 0,
            worker: Some(1234),
            public: String::new(),
            peer: String::new(),
            observation: None,
        }));
        let wake = Handle::new(unsafe { CreateEventW(null(), 0, 0, null()) }).unwrap();
        (profile, state, wake)
    }
    #[test]
    fn only_the_supervised_system_worker_can_report_and_missing_measurements_are_unknown() {
        let (profile, state, wake) = fixture();
        state.lock().unwrap().peer = "paired fixture".into();
        assert!(!reply(&profile, &state.lock().unwrap()).known);
        for (sid, pid, report_pid) in [
            ("owner", 1234, 1234),
            ("S-1-5-18", 999, 999),
            ("S-1-5-18", 1234, 999),
        ] {
            let response = request(
                &profile,
                &state,
                wake.0 as usize,
                ipc::Client {
                    sid: sid.into(),
                    pid,
                },
                Request::Report {
                    report: WorkerReport {
                        pid: report_pid,
                        signaling: Signaling::Connected,
                        session_active: true,
                    },
                },
            );
            assert!(response.error.is_some());
            assert!(state.lock().unwrap().observation.is_none());
        }
        let response = request(
            &profile,
            &state,
            wake.0 as usize,
            ipc::Client {
                sid: "S-1-5-18".into(),
                pid: 1234,
            },
            Request::Report {
                report: WorkerReport {
                    pid: 1234,
                    signaling: Signaling::Connected,
                    session_active: true,
                },
            },
        );
        assert!(response.known);
        assert!(response.session_active);
        assert_eq!(response.signaling, Signaling::Connected);
        state.lock().unwrap().observation.as_mut().unwrap().1 =
            Instant::now() - Duration::from_secs(4);
        assert!(!reply(&profile, &state.lock().unwrap()).known);
        state.lock().unwrap().worker = None;
        assert_eq!(
            reply(&profile, &state.lock().unwrap()).signaling,
            Signaling::Disconnected
        );
        std::fs::remove_dir(profile.root).unwrap();
    }
    #[test]
    fn diagnostics_require_the_controller_and_keep_the_worker_running() {
        let (profile, state, wake) = fixture();
        let change = |sid, enabled| {
            request(
                &profile,
                &state,
                wake.0 as usize,
                ipc::Client { sid, pid: 3 },
                Request::Diagnostics { enabled },
            )
        };
        let spectator = |sid, enabled| {
            request(
                &profile,
                &state,
                wake.0 as usize,
                ipc::Client { sid, pid: 3 },
                Request::Spectator { enabled },
            )
        };
        assert!(spectator("untrusted".into(), true).error.is_some());
        assert!(!profile.spectator().exists());
        for enabled in [true, false] {
            assert_eq!(
                spectator(ipc::current_sid().unwrap(), enabled).spectator,
                Some(enabled)
            );
            assert_eq!(profile.spectator().exists(), enabled);
        }
        let mapping = |sid, enabled| {
            request(
                &profile,
                &state,
                wake.0 as usize,
                ipc::Client { sid, pid: 3 },
                Request::PortMapping { enabled },
            )
        };
        assert!(mapping("untrusted".into(), true).error.is_some());
        assert!(!profile.mapping_permission().exists());
        for enabled in [true, false] {
            assert_eq!(
                mapping(ipc::current_sid().unwrap(), enabled).port_mapping,
                Some(enabled)
            );
        }
        assert!(change("untrusted".into(), true).error.is_some());
        assert_eq!(
            change(ipc::current_sid().unwrap(), true).diagnostics,
            Some(true)
        );
        assert_eq!(
            change(ipc::current_sid().unwrap(), false).diagnostics,
            Some(false)
        );
        let shared = state.lock().unwrap();
        assert_eq!(
            (shared.worker, shared.revision, shared.policy.connect),
            (Some(1234), 0, true)
        );
        std::fs::remove_dir(profile.root).unwrap();
    }
    #[test]
    fn public_pairing_controls_do_not_overwrite_identity_or_persist_a_manual_disconnect() {
        let (profile, state, wake) = fixture();
        let client = || ipc::Client {
            sid: ipc::current_sid().unwrap(),
            pid: std::process::id(),
        };
        assert!(request(
            &profile,
            &state,
            wake.0 as usize,
            client(),
            Request::Pair {
                key: "invalid".into()
            }
        )
        .error
        .is_some());
        let public = request(
            &profile,
            &state,
            wake.0 as usize,
            client(),
            Request::PublicKey {},
        );
        assert!(public.error.is_none());
        assert!(!public.public_key.is_empty());
        let identity = std::fs::read(profile.identity()).unwrap();
        let key = evoparseq_core::secure::Identity::generate()
            .public
            .to_string();
        assert!(request(
            &profile,
            &state,
            wake.0 as usize,
            client(),
            Request::Pair { key: key.clone() }
        )
        .error
        .is_none());
        assert_eq!(profile.peer().unwrap(), key);
        assert_eq!(std::fs::read(profile.identity()).unwrap(), identity);
        assert!(request(
            &profile,
            &state,
            wake.0 as usize,
            client(),
            Request::Connect {}
        )
        .error
        .is_none());
        assert!(
            !request(
                &profile,
                &state,
                wake.0 as usize,
                client(),
                Request::Disconnect {}
            )
            .desired
        );
        assert!(
            read_limited::<Policy>(&profile.root.join("control.json"))
                .unwrap()
                .connect
        );
        assert!(
            request(
                &profile,
                &state,
                wake.0 as usize,
                client(),
                Request::Reconnect {}
            )
            .desired
        );
        std::fs::remove_file(profile.root.join("control.json")).unwrap();
        std::fs::remove_file(profile.settings()).unwrap();
        std::fs::remove_file(profile.identity()).unwrap();
        std::fs::remove_dir(profile.root).unwrap();
    }
    #[test]
    fn controller_thread_is_joined_during_unwind_before_borrowed_handles_close() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let observed = shutdown.clone();
        let exited = Arc::new(AtomicBool::new(false));
        let result = exited.clone();
        let outcome = std::panic::catch_unwind(move || {
            let thread = std::thread::spawn(move || {
                while !observed.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                result.store(true, Ordering::Release);
            });

            let _controller = ControllerThread {
                shutdown,
                thread: Some(thread),
            };
            panic!("isolated cleanup fixture");
        });
        assert!(outcome.is_err());
        assert!(exited.load(Ordering::Acquire));
    }
    #[test]
    fn isolated_scm_registration_measures_real_startup_policy_without_starting_a_worker() {
        unsafe {
            let manager = manager(SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT).unwrap();
            let name = wide(format!(
                "EvoParseq.Test.{}",
                evoparseq_core::signaling::session_id().unwrap()
            ));
            let service_name = String::from_utf16_lossy(&name[..name.len() - 1]);
            assert!(!installed_named(&service_name).unwrap());
            assert!(
                installed_named("invalid/service/name").is_err(),
                "SCM errors must not be reported as absence"
            );
            // Deliberately nonexistent binary: the fixture is never started and
            // cannot capture, connect, use credentials or launch a media worker.
            let image =
                wide(std::env::temp_dir().join("EvoParseq-nonexistent-service-fixture.exe"));
            let raw = CreateServiceW(
                manager.0,
                name.as_ptr(),
                name.as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_DEMAND_START,
                SERVICE_ERROR_NORMAL,
                image.as_ptr(),
                null(),
                null_mut(),
                null(),
                null(),
                null(),
            );
            struct Fixture(Scm);
            impl Drop for Fixture {
                fn drop(&mut self) {
                    unsafe {
                        DeleteService(self.0 .0);
                    }
                }
            }
            let fixture = Fixture(Scm::new(raw).unwrap());
            assert!(
                installed_named(&service_name).unwrap(),
                "a stopped service is still installed"
            );
            assert_eq!(
                status(fixture.0 .0).unwrap().dwCurrentState,
                SERVICE_STOPPED
            );
            assert!(!startup_for(&fixture.0).unwrap());
            set_startup_for(&fixture.0, true).unwrap();
            assert!(startup_for(&fixture.0).unwrap());
            set_startup_for(&fixture.0, false).unwrap();
            assert!(!startup_for(&fixture.0).unwrap());
            assert_eq!(status(fixture.0 .0).unwrap().dwProcessId, 0);
        }
    }
}
