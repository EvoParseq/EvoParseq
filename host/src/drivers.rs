//! Automatic driver checks for host installation, upgrade and repair. Never import certificates or alter driver policy.
use super::platform::{self, check, wide};
use anyhow::{ensure, Context, Result};
use std::{
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::*,
    Foundation::*,
    System::{Registry::*, Threading::*},
    UI::{Shell::*, WindowsAndMessaging::*},
};

#[derive(Clone, Copy)]
struct Package {
    name: &'static str,
    hardware: &'static str,
    instance: &'static str,
    inf: &'static str,
    class: windows_sys::core::GUID,
}
const DISPLAY: Package = Package {
    name: "Rubylight virtual display",
    hardware: r"Root\RubylightVDisplay",
    instance: r"ROOT\EVOPARSEQDISPLAY\0000",
    inf: "rubylight_vdisplay.inf",
    class: GUID_DEVCLASS_DISPLAY,
};
const INPUT: Package = Package {
    name: "Rubylight virtual keyboard and mouse",
    hardware: r"Root\RubylightVirtualGamepad",
    instance: r"ROOT\EVOPARSEQINPUT\0000",
    inf: "rubylight_vgamepad.inf",
    class: GUID_DEVCLASS_SYSTEM,
};
const PACKAGES: [Package; 2] = [DISPLAY, INPUT];

fn needs_setup(mut state: impl FnMut(Package) -> StartupCheck) -> bool {
    PACKAGES
        .into_iter()
        .any(|package| !matches!(state(package), Ok(("current", _))))
}
fn message(text: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(text).as_ptr(),
            wide("EvoParseq Host").as_ptr(),
            MB_OK | MB_ICONWARNING,
        );
    }
}
// A successful MSI exit only confirms the host. Silent deployment tools can
// query driver readiness independently, including after a required restart.
pub(super) fn status() -> Result<()> {
    driver_readiness(|p| p.status_in(&p.devices()?))
}

fn driver_readiness(mut ready: impl FnMut(Package) -> Result<&'static str>) -> Result<()> {
    let report = |result: Result<&'static str>| match result {
        Ok(state) => state.to_owned(),
        Err(error) => format!("query failed ({error})"),
    };
    let display = report(ready(DISPLAY));
    let hid = report(ready(INPUT));
    ensure!(display=="current" && hid=="current",
        "Driver readiness not confirmed (display={display}, hid={hid}). Check Windows policy and run Repair or restart.");
    Ok(())
}

pub(super) fn prompt() -> Result<()> {
    // An uncertain read only requests elevated inspection. The installer checks again.
    if !needs_setup(Package::private_state) {
        return Ok(());
    }
    let exe = wide(platform::installed_executable()?);
    let args = wide("installer drivers");
    let verb = wide("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: args.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: strings outlive the synchronous ShellExecute call. Run on the
    // installing user's desktop, so Windows can display publisher approval.
    unsafe {
        if ShellExecuteExW(&mut info) == 0 {
            message("Host installed. Driver setup requires administrator approval. Run Repair to retry.");
            anyhow::bail!("driver elevation denied");
        }
        let process = platform::Handle::new(info.hProcess)?;
        let mut exit = 0;
        if WaitForSingleObject(process.0, INFINITE) != WAIT_OBJECT_0
            || GetExitCodeProcess(process.0, &mut exit) == 0
            || exit != 0
        {
            message("Driver setup could not finish. Run Repair to retry.");
            anyhow::bail!("driver setup process failed");
        }
    }
    Ok(())
}
pub(super) fn install(quiet: bool) -> Result<()> {
    // This dedicated MSI process exits after setup. Never prompt in session zero.
    if quiet {
        unsafe {
            SetupSetNonInteractiveMode(1);
        }
    }
    let exe = platform::installed_executable()?;
    let folder = exe.parent().context("missing program directory")?;
    let _pin = platform::protected_directory(folder, super::installer::PROGRAM_ACL)?;
    check_packages(quiet, |package| package.install(folder, quiet), message)
}

fn check_packages(
    quiet: bool,
    mut run: impl FnMut(Package) -> Result<Install>,
    mut notify: impl FnMut(&str),
) -> Result<()> {
    let mut incomplete = false;
    for package in PACKAGES {
        let outcome = run(package);
        if quiet {
            incomplete |= matches!(outcome, Err(_) | Ok(Install::RestartRequired));
        } else if let Some(text) = package.notice(outcome) {
            notify(&text);
        }
    }
    ensure!(
        !incomplete,
        "Driver setup requires interactive Repair or restart"
    );
    Ok(())
}
enum Existing {
    Private(SP_DEVINFO_DATA),
    Shared(SP_DEVINFO_DATA),
    Missing,
}

impl Existing {
    fn consider(&mut self, data: SP_DEVINFO_DATA, owned: bool) -> bool {
        if owned {
            *self = Self::Private(data);
            true
        } else {
            *self = Self::Shared(data);
            false
        }
    }
}

struct Devices(HDEVINFO);
impl Drop for Devices {
    fn drop(&mut self) {
        unsafe {
            SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}
fn blank() -> SP_DEVINFO_DATA {
    SP_DEVINFO_DATA {
        cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    }
}
fn matches_id(ids: &[u16], wanted: &str) -> bool {
    ids.split(|c| *c == 0)
        .take_while(|id| !id.is_empty())
        .any(|id| String::from_utf16_lossy(id).eq_ignore_ascii_case(wanted))
}
#[derive(Debug, PartialEq, Eq)]
enum Install {
    Active,
    RestartRequired,
    Shared,
}
fn shared_device(display: bool, version: Option<&str>, started: bool) -> Result<Install> {
    ensure!(started && current(display,version),"Shared Rubylight device unavailable or outdated. Enable or update it with its original installer first.");
    Ok(Install::Shared)
}

const BUNDLED: [u16; 4] = [8, 1, 6, 8658];
fn parse_version(text: &str) -> Option<[u16; 4]> {
    let mut fields = text.split('.');
    let mut v = [0; 4];
    for field in &mut v {
        *field = fields.next()?.parse().ok()?;
    }
    fields.next().is_none().then_some(v)
}
fn current(display: bool, version: Option<&str>) -> bool {
    version
        .and_then(parse_version)
        .is_some_and(|v| v >= BUNDLED && !(display && v == [10, 0, 28000, 2526]))
}

fn driver_version(key: HKEY) -> Option<String> {
    let mut buf = [0u16; 64];
    let mut bytes = std::mem::size_of_val(&buf) as u32;
    // SAFETY: RegGetValue receives a fixed writable buffer and its size in bytes.
    let status = unsafe {
        RegGetValueW(
            key,
            null(),
            wide("DriverVersion").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    String::from_utf16(&buf[..buf.iter().position(|v| *v == 0)?]).ok()
}

fn installed_version(list: &Devices, data: &SP_DEVINFO_DATA) -> Option<String> {
    // SAFETY: data belongs to this live list. Only read the device's software key.
    unsafe {
        let key = SetupDiOpenDevRegKey(
            list.0,
            data,
            DICS_FLAG_GLOBAL,
            0,
            DIREG_DRV,
            KEY_QUERY_VALUE,
        );
        if key == INVALID_HANDLE_VALUE {
            return None;
        }
        let version = driver_version(key);
        RegCloseKey(key);
        version
    }
}

fn missing_driver(status: u32, flags: u32, problem: u32) -> bool {
    status == CR_SUCCESS
        && flags & DN_STARTED == 0
        && flags & DN_HAS_PROBLEM != 0
        && matches!(problem, CM_PROB_FAILED_INSTALL | CM_PROB_NOT_CONFIGURED)
}

fn refresh(
    display: bool,
    version: Option<&str>,
    missing: bool,
    stage: impl FnOnce() -> Result<()>,
    bind: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    ensure!(
        version.and_then(parse_version).is_some() || (version.is_none() && missing),
        "Cannot compare installed driver version. Check Device Manager before retrying."
    );
    if current(display, version) {
        return Ok(false);
    }
    // Windows ranks by hardware match, signature and date before version.
    // In particular, the older VDD reports 10.0.28000.2526.
    stage()?;
    bind()
}

// Restrict startup errors to known operations and numeric Windows codes.
type StartupCheck = std::result::Result<(&'static str, Option<[u16; 4]>), (&'static str, u32)>;

impl Package {
    // Read the two private nodes by instance ID. Do not enumerate unrelated devices,
    // rebind anything or open a publisher dialog during service startup.
    fn private_state(self) -> StartupCheck {
        // SAFETY: the empty info set is owned here and data has the required cbSize.
        let handle = unsafe { SetupDiCreateDeviceInfoList(&self.class, null_mut()) };
        if handle == -1 {
            return Err(("create_list", unsafe { GetLastError() }));
        }
        let list = Devices(handle);
        let mut data = blank();
        let instance = wide(self.instance);
        // SAFETY: the instance string and device data live through the call.
        unsafe {
            if SetupDiOpenDeviceInfoW(list.0, instance.as_ptr(), null_mut(), 0, &mut data) == 0 {
                return Err(("open_device", GetLastError()));
            }
        }
        self.node_state(&list, &data)
    }
    fn node_state(self, list: &Devices, data: &SP_DEVINFO_DATA) -> StartupCheck {
        let (mut flags, mut problem) = (0, 0);
        // SAFETY: list owns this devnode and both outputs are writable.
        unsafe {
            let status = CM_Get_DevNode_Status(&mut flags, &mut problem, data.DevInst, 0);
            if status != CR_SUCCESS {
                return Err(("devnode_status", status));
            }
        }
        Ok(self.health(
            installed_version(list, data).as_deref(),
            flags & DN_STARTED != 0,
        ))
    }
    fn startup_event(self, result: StartupCheck) -> (&'static str, serde_json::Value) {
        let error = result
            .err()
            .map(|(operation, code)| serde_json::json!({"operation":operation,"code":code}));
        let (state, version) = result.unwrap_or(("unknown", None));
        let level = if state != "current" { "WARN" } else { "INFO" };
        (
            level,
            serde_json::json!({"component":self.name,"private_instance":state,"query_failed":error.is_some(),"error":error,"version":version,"bundled":BUNDLED}),
        )
    }

    fn health(self, version: Option<&str>, started: bool) -> (&'static str, Option<[u16; 4]>) {
        let number = version.and_then(parse_version);
        let state = if !started {
            "not_started"
        } else if number.is_none() {
            "unknown"
        } else if current(self.hardware == DISPLAY.hardware, version) {
            "current"
        } else {
            "older"
        };
        (state, number)
    }

    fn notice(self, outcome: Result<Install>) -> Option<String> {
        match outcome {
            Ok(Install::Active) => None,
            Ok(Install::RestartRequired) => {
                Some("Windows requires a restart to finish driver installation.".into())
            }
            Ok(Install::Shared) => Some(format!(
                "{} is already provided by another installer. EvoParseq will use that device \
                 and leave it installed on removal.",
                self.name
            )),
            Err(error) => Some(format!(
                "{} installation could not be confirmed. Check the publisher and device policy, \
                 then retry from setup. The host remains installed.\n\n{error:#}",
                self.name
            )),
        }
    }

    fn confirm_update(
        self,
        reboot: bool,
        read: impl FnOnce() -> Option<String>,
    ) -> Result<Install> {
        if reboot {
            // The final binding is checked by verify_after_restart, never report Active yet.
            return Ok(Install::RestartRequired);
        }
        let active = read().context("Windows did not report the active driver version")?;
        ensure!(
            current(self.hardware == DISPLAY.hardware, Some(&active)),
            "Windows retained an older driver. Check the device in Device Manager."
        );
        Ok(Install::Active)
    }

    fn devices(self) -> Result<Devices> {
        let list = unsafe { SetupDiGetClassDevsW(&self.class, null(), null_mut(), 0) };
        ensure!(list != -1, "Cannot enumerate display/input devices");
        Ok(Devices(list))
    }
    // Installation reuses any compatible device. Removal must match both
    // the located devnode and our exact instance, regardless of enumeration order.
    fn accepts(self, owner: Option<u32>, node: u32, instance: &[u16]) -> bool {
        owner.is_none_or(|owned| owned == node && matches_id(instance, self.instance))
    }
    fn existing(self, list: &Devices, owner: Option<u32>) -> Result<Existing> {
        let mut index = 0;
        let mut found = Existing::Missing;
        loop {
            let mut data = blank();
            // SAFETY: SetupAPI receives initialized structures and explicit buffer lengths.
            unsafe {
                if SetupDiEnumDeviceInfo(list.0, index, &mut data) == 0 {
                    if GetLastError() == ERROR_NO_MORE_ITEMS {
                        return Ok(found);
                    }
                    return Err(std::io::Error::last_os_error().into());
                }
                index += 1;
                let mut ids = [0u16; 2048];
                if SetupDiGetDeviceRegistryPropertyW(
                    list.0,
                    &data,
                    SPDRP_HARDWAREID,
                    null_mut(),
                    ids.as_mut_ptr().cast(),
                    std::mem::size_of_val(&ids) as u32,
                    null_mut(),
                ) == 0
                {
                    if GetLastError() == ERROR_INVALID_DATA {
                        continue;
                    }
                    return Err(std::io::Error::last_os_error().into());
                }
                if matches_id(&ids, self.hardware) {
                    let mut id = [0u16; 256];
                    check(SetupDiGetDeviceInstanceIdW(
                        list.0,
                        &data,
                        id.as_mut_ptr(),
                        id.len() as u32,
                        null_mut(),
                    ))?;
                    if self.accepts(owner, data.DevInst, &id)
                        && found.consider(data, matches_id(&id, self.instance))
                    {
                        return Ok(found);
                    }
                }
            }
        }
    }
    fn check_shared(self, list: &Devices, data: &SP_DEVINFO_DATA) -> Result<Install> {
        // A second device makes the single control interface ambiguous. Only its owner may update it.
        let (mut status, mut problem) = (0, 0);
        // SAFETY: status and problem are writable and the node belongs to this list.
        let cr = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, data.DevInst, 0) };
        shared_device(
            self.hardware == DISPLAY.hardware,
            installed_version(list, data).as_deref(),
            cr == CR_SUCCESS && status & DN_STARTED != 0,
        )
    }

    fn update_private(
        self,
        list: &Devices,
        data: &SP_DEVINFO_DATA,
        path: &Path,
    ) -> Result<Install> {
        let display = self.hardware == DISPLAY.hardware;
        let version = installed_version(list, data);
        // A registered node with a failed first install has no driver to compare.
        // Never infer that state from an inaccessible version alone.
        let missing = version.is_none() && {
            let (mut flags, mut problem) = (0, 0);
            // SAFETY: the live device list owns this devnode. Both outputs are writable.
            let status =
                unsafe { CM_Get_DevNode_Status(&mut flags, &mut problem, data.DevInst, 0) };
            missing_driver(status, flags, problem)
        };
        refresh(
            display,
            version.as_deref(),
            missing,
            || {
                verify(path.parent().context("missing driver directory")?, self.inf)?;
                // SAFETY: verified, pinned package. Leave signature and publisher policy to Windows.
                unsafe {
                    check(SetupCopyOEMInfW(
                        wide(path).as_ptr(),
                        null(),
                        SPOST_PATH,
                        0,
                        null_mut(),
                        0,
                        null_mut(),
                        null_mut(),
                    ))
                }
            },
            || {
                let mut reboot = 0;
                // SAFETY: bind the best staged match only to our instance. Never uninstall on update failure.
                unsafe {
                    check(DiInstallDevice(
                        null_mut(),
                        list.0,
                        data,
                        null(),
                        0,
                        &mut reboot,
                    ))?;
                }
                Ok(reboot != 0)
            },
        )
        .and_then(|reboot| self.confirm_update(reboot, || installed_version(list, data)))
    }
    fn status_in(self, list: &Devices) -> Result<&'static str> {
        let data = match self.existing(list, None)? {
            Existing::Private(data) | Existing::Shared(data) => data,
            Existing::Missing => return Ok("missing"),
        };
        self.node_state(list, &data)
            .map(|(state, _)| state)
            .map_err(|(operation, code)| anyhow::anyhow!("{operation} ({code})"))
    }

    fn install(self, folder: &Path, quiet: bool) -> Result<Install> {
        self.install_in(&self.devices()?, folder, quiet)
    }

    fn install_in(self, list: &Devices, folder: &Path, quiet: bool) -> Result<Install> {
        let existing = self.existing(list, None)?;
        let path = folder.join(self.inf);
        match existing {
            Existing::Private(data) => return self.update_private(list, &data, &path),
            Existing::Shared(data) => return self.check_shared(list, &data),
            Existing::Missing => {}
        }
        verify(folder, self.inf)?;
        let mut data = blank();
        let mut ids = wide(self.hardware);
        ids.push(0);
        let mut reboot = 0;
        // SAFETY: never generate a second node or force a downgrade. Use the fixed
        // private instance ID so other products' device nodes survive removal.
        unsafe {
            check(SetupDiCreateDeviceInfoW(
                list.0,
                wide(self.instance).as_ptr(),
                &self.class,
                null(),
                null_mut(),
                0,
                &mut data,
            ))?;
            check(SetupDiSetDeviceRegistryPropertyW(
                list.0,
                &mut data,
                SPDRP_HARDWAREID,
                ids.as_ptr().cast(),
                (ids.len() * 2) as u32,
            ))?;
            check(SetupDiCallClassInstaller(DIF_REGISTERDEVICE, list.0, &data))?;
            if UpdateDriverForPlugAndPlayDevicesW(
                null_mut(),
                ids.as_ptr(),
                wide(path).as_ptr(),
                if quiet { INSTALLFLAG_NONINTERACTIVE } else { 0 },
                &mut reboot,
            ) == 0
            {
                let error = std::io::Error::last_os_error();
                check(DiUninstallDevice(null_mut(), list.0, &data, 0, &mut reboot))
                    .context("driver rollback failed")?;
                return Err(error.into());
            }
        }
        self.confirm_update(reboot != 0, || installed_version(list, &data))
    }
}
// A reboot may have been required after SetupAPI returned. Recheck at every
// service start without persistent markers, independent of the media session.
pub(super) fn verify_after_restart(folder: &Path) {
    for package in PACKAGES {
        if folder.join(package.inf).is_file() {
            let (level, details) = package.startup_event(package.private_state());
            crate::event_log::record(level, "driver_startup_check", details);
        }
    }
}

pub(super) fn uninstall() -> Result<()> {
    for package in [DISPLAY, INPUT] {
        let mut node = 0;
        let state = unsafe {
            CM_Locate_DevNodeW(
                &mut node,
                wide(package.instance).as_ptr(),
                CM_LOCATE_DEVNODE_PHANTOM,
            )
        };
        if state == CR_NO_SUCH_DEVNODE {
            continue;
        }
        ensure!(state == CR_SUCCESS, "Cannot check virtual device ownership");
        let list = package.devices()?;
        if let Existing::Private(data) = package.existing(&list, Some(node))? {
            let mut reboot = 0;
            unsafe {
                check(DiUninstallDevice(null_mut(), list.0, &data, 0, &mut reboot))?;
            }
        }
    }
    Ok(())
}
fn verify(folder: &Path, inf: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    for ext in ["inf", "cat", "dll"] {
        let name = Path::new(inf).with_extension(ext);
        let digest = include_str!("../drivers.sha256")
            .lines()
            .filter_map(|line| line.split_once(' '))
            .find(|(n, _)| Path::new(n) == name)
            .context("unrecognized package")?
            .1;
        let file = folder.join(name);
        let meta = file.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= 16 * 1024 * 1024,
            "driver file invalid"
        );
        ensure!(
            format!("{:x}", Sha256::digest(std::fs::read(file)?)) == digest,
            "driver integrity check failed"
        );
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    fn isolated_set(package: Package) -> Devices {
        // Empty SetupAPI list. No enumeration of installed hardware.
        let list = Devices(unsafe { SetupDiCreateDeviceInfoList(&package.class, null_mut()) });
        assert_ne!(list.0, -1);
        list
    }
    #[test]
    fn read_only_status_reports_both_empty_sets() {
        let display = isolated_set(DISPLAY);
        let input = isolated_set(INPUT);
        let result = driver_readiness(|p| {
            p.status_in(if p.instance == DISPLAY.instance {
                &display
            } else {
                &input
            })
        });
        let error = result.unwrap_err().to_string();
        assert!(error.contains("display=missing, hid=missing"));
        assert!(error.contains("Repair"));
        for package in PACKAGES {
            let list = isolated_set(package);
            assert_eq!(package.status_in(&list).unwrap(), "missing");
            assert!(matches!(
                package.existing(&list, None).unwrap(),
                Existing::Missing
            ));
        }
    }

    #[test]
    fn unknown_package_is_rejected_before_registration_in_both_modes() {
        for package in PACKAGES {
            let fixture = Package {
                instance: r"ROOT\EVOPARSEQUNTRUSTEDFIXTURE\0000",
                hardware: r"Root\EvoParseqUntrustedFixture",
                inf: "untrusted-fixture.inf",
                ..package
            };
            let list = isolated_set(fixture);
            for quiet in [true, false] {
                let error = fixture
                    .install_in(&list, Path::new(env!("CARGO_MANIFEST_DIR")), quiet)
                    .unwrap_err();
                assert!(error.to_string().contains("unrecognized package"));
                assert!(matches!(
                    fixture.existing(&list, None).unwrap(),
                    Existing::Missing
                ));
                // No device was even created in the private info set.
                let mut data = blank();
                unsafe {
                    assert_eq!(SetupDiEnumDeviceInfo(list.0, 0, &mut data), 0);
                    assert_eq!(GetLastError(), ERROR_NO_MORE_ITEMS);
                }
            }
        }
    }

    #[test]
    fn corrupt_bundled_inf_cannot_create_a_new_device_or_rebind_an_old_one() {
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                for package in PACKAGES {
                    let _ = std::fs::remove_file(self.0.join(package.inf));
                }
                let _ = std::fs::remove_dir(&self.0);
            }
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "evoparseq-driver-check-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&path).unwrap();
        let fixture = Fixture(path);
        let folder = fixture.0.as_path();
        for package in PACKAGES {
            let path = folder.join(package.inf);
            std::fs::write(&path, b"invalid INF fixture").unwrap();
            let list = isolated_set(package);
            let error = package.install_in(&list, folder, true).unwrap_err();
            assert!(error.to_string().contains("driver integrity check failed"));
            assert_eq!(package.status_in(&list).unwrap(), "missing");
            let stage = || verify(folder, package.inf);
            assert!(refresh(
                package.hardware == DISPLAY.hardware,
                Some("7.9.6.8416"),
                false,
                stage,
                || panic!("must not bind unverified payloads")
            )
            .is_err());
        }
    }
    #[test]
    fn reboot_checks_are_read_only_and_never_report_unavailable_versions_as_current() {
        for package in [DISPLAY, INPUT] {
            let absent = Package {
                instance: r"ROOT\EVOPARSEQMISSINGFIXTURE\0000",
                ..package
            };
            assert!(absent.private_state().is_err());
            let (level, missing) = absent.startup_event(absent.private_state());
            assert_eq!(level, "WARN");
            assert_eq!(missing["query_failed"], true);
            assert_eq!(missing["error"]["operation"], "open_device");
            assert!(missing["error"]["code"].is_u64());
            for (operation, code) in [
                ("create_list", ERROR_ACCESS_DENIED),
                ("devnode_status", CR_NO_SUCH_DEVNODE),
            ] {
                let (level, failure) = package.startup_event(Err((operation, code)));
                assert_eq!(level, "WARN");
                assert_eq!(failure["error"]["operation"], operation);
                assert_eq!(failure["error"]["code"], code);
                assert!(failure["version"].is_null());
            }
            assert_eq!(missing["private_instance"], "unknown");
            assert!(missing["version"].is_null());
            assert!(!missing.to_string().contains("MISSINGFIXTURE"));
            for (version, started, expected, severity) in [
                ("8.1.6.8658", true, "current", "INFO"),
                ("8.1.6.8658", false, "not_started", "WARN"),
                ("7.9.6.8416", true, "older", "WARN"),
                ("unknown", true, "unknown", "WARN"),
            ] {
                let (level, details) =
                    package.startup_event(Ok(package.health(Some(version), started)));
                assert_eq!(level, severity);
                assert_eq!(details["component"], package.name);
                assert_eq!(details["query_failed"], false);
                assert!(details["error"].is_null());
                assert_eq!(details["private_instance"], expected);
                assert_eq!(details["bundled"], serde_json::json!(BUNDLED));
                assert_eq!(
                    details["version"],
                    serde_json::json!(parse_version(version))
                );
            }
            assert_eq!(
                package.health(Some("8.1.6.8658"), true),
                ("current", Some(BUNDLED))
            );
            assert_eq!(
                package.health(Some("8.1.6.8658"), false),
                ("not_started", Some(BUNDLED))
            );
            assert_eq!(package.health(Some("8.1.6.8669"), true).0, "current");
            assert_eq!(package.health(None, true), ("unknown", None));
            assert_eq!(
                package.health(Some("private untrusted text"), true),
                ("unknown", None)
            );
            assert_eq!(package.health(Some("7.9.6.8416"), true).0, "older");
        }
        assert_eq!(DISPLAY.health(Some("10.0.28000.2526"), true).0, "older");
        verify_after_restart(Path::new("missing-fixture"));
    }
    #[test]
    fn report_selected_package_and_verify_what_windows_actually_bound() {
        for package in [DISPLAY, INPUT] {
            let restart = package
                .confirm_update(true, || panic!("version is not final until reboot"))
                .unwrap();
            assert_eq!(restart, Install::RestartRequired);
            assert!(package.notice(Ok(restart)).unwrap().contains("restart"));
            let shared = package.notice(Ok(Install::Shared)).unwrap();
            assert!(shared.contains(package.name));
            assert!(shared.contains("leave it installed"));
            for version in ["8.1.6.8658", "8.1.7.1"] {
                let result = package
                    .confirm_update(false, || Some(version.into()))
                    .unwrap();
                assert_eq!(result, Install::Active);
                assert_eq!(package.notice(Ok(result)), None);
            }
            for version in [None, Some("7.9.6.8416"), Some("8.1.6.8657"), Some("bad")] {
                let result = package.confirm_update(false, || version.map(str::to_owned));
                assert!(result.is_err());
                let message = package.notice(result).unwrap();
                assert!(message.contains(package.name));
                assert!(message.contains("host remains installed"));
                assert!(message.contains(if version.is_some() {
                    "older driver"
                } else {
                    "active driver version"
                }));
            }
        }
        assert!(DISPLAY
            .confirm_update(false, || Some("10.0.28000.2526".into()))
            .is_err());
    }
    #[test]
    fn shared_install_is_explicit_and_needs_a_started_compatible_device() {
        for display in [false, true] {
            assert_eq!(
                shared_device(display, Some("8.1.6.8658"), true).unwrap(),
                Install::Shared
            );
            assert!(shared_device(display, Some("8.1.6.8658"), false).is_err());
            assert!(shared_device(display, None, true).is_err());
            assert!(shared_device(display, Some("7.9.6.8416"), true).is_err());
        }
        assert!(shared_device(true, Some("10.0.28000.2526"), true).is_err());
    }
    #[test]
    fn inspect_unregistered_fixture_without_changing_installed_devices() {
        // A private in-memory SetupAPI set. Never register or install the fixture.
        let list = Devices(unsafe { SetupDiCreateDeviceInfoList(&INPUT.class, null_mut()) });
        assert_ne!(list.0, -1);
        let mut data = blank();
        assert!(INPUT.check_shared(&list, &data).is_err());
        assert_eq!(driver_version(INVALID_HANDLE_VALUE), None);
        unsafe {
            check(SetupDiCreateDeviceInfoW(
                list.0,
                wide("EvoParseqFixture").as_ptr(),
                &INPUT.class,
                null(),
                null_mut(),
                DICD_GENERATE_ID,
                &mut data,
            ))
            .unwrap();
        }
        assert_eq!(installed_version(&list, &data), None);
        let state = INPUT.node_state(&list, &data);
        assert!(!matches!(state, Ok(("current", _))));
        let (level, event) = INPUT.startup_event(state);
        assert_eq!(level, "WARN");
        assert!(event["version"].is_null());
        assert!(INPUT.check_shared(&list, &data).is_err());
        assert!(matches!(
            INPUT.existing(&list, None).unwrap(),
            Existing::Missing
        ));
        assert!(INPUT.update_private(&list, &data, Path::new("")).is_err());
    }
    #[test]
    fn update_ranks_old_vdd_and_hid_and_preserves_existing_nodes_on_failure() {
        for version in [
            "8.1.6.8658",
            "8.1.6.8669",
            "8.2.0.0",
            "9.0.0.0",
            "10.0.28000.2527",
        ] {
            assert!(!refresh(true, Some(version), false, || panic!(), || panic!()).unwrap());
        }
        assert!(current(false, Some("10.0.28000.2526")));
        for v in [
            Some("7.9.6.8416"),
            Some("10.0.28000.2526"),
            Some("8.1.6.8657"),
        ] {
            let staged = std::cell::Cell::new(false);
            assert!(refresh(
                true,
                v,
                false,
                || {
                    staged.set(true);
                    Ok(())
                },
                || Ok(staged.get())
            )
            .unwrap());
            assert!(!refresh(true, v, false, || Ok(()), || Ok(false)).unwrap());
            assert!(refresh(true, v, false, || bail!("approval denied"), || panic!()).is_err());
            assert!(refresh(true, v, false, || Ok(()), || bail!("device removed")).is_err());
        }
    }
    #[test]
    fn only_a_private_instance_can_enter_the_update_path() {
        for package in [DISPLAY, INPUT] {
            let mut found = Existing::Missing;
            let mut other = blank();
            other.DevInst = 13;
            assert!(!found.consider(
                other,
                matches_id(&wide("ROOT\\OTHER\\0000"), package.instance)
            ));
            assert!(matches!(found, Existing::Shared(device) if device.DevInst == 13));
            let mut own = blank();
            own.DevInst = 15;
            assert!(found.consider(
                own,
                matches_id(
                    &wide(package.instance.to_ascii_lowercase()),
                    package.instance
                )
            ));
            assert!(matches!(found, Existing::Private(device) if device.DevInst == 15));
        }
    }
    #[test]
    fn removal_finds_private_node_after_a_shared_hardware_match() {
        for package in [DISPLAY, INPUT] {
            let peers = [
                (11, wide("ROOT\\OTHER\\0000")),
                (22, wide(package.instance)),
            ];
            let select = |owner| {
                peers
                    .iter()
                    .find(|(node, id)| package.accepts(owner, *node, id))
                    .map(|pair| pair.0)
            };
            assert_eq!(select(None), Some(11));
            assert_eq!(select(Some(22)), Some(22));
            assert_eq!(select(Some(11)), None);
            assert_eq!(select(Some(33)), None);
        }
    }
    #[test]
    fn silent_deployment_requires_both_drivers_to_be_confirmed() {
        for display in ["current", "missing", "not_started", "unknown", "older"] {
            for hid in ["current", "missing", "not_started", "unknown", "older"] {
                let mut queried = Vec::new();
                let result = driver_readiness(|p| {
                    queried.push(p.instance);
                    Ok(if p.instance == DISPLAY.instance {
                        display
                    } else {
                        hid
                    })
                });
                assert_eq!(queried, [DISPLAY.instance, INPUT.instance]);
                assert_eq!(result.is_ok(), display == "current" && hid == "current");
                if let Err(error) = result {
                    assert!(error
                        .to_string()
                        .contains(&format!("display={display}, hid={hid}")));
                }
            }
        }
        let error = driver_readiness(|p| {
            if p.instance == DISPLAY.instance {
                bail!("denied")
            } else {
                Ok("current")
            }
        })
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("display=query failed (denied), hid=current"));
    }
    #[test]
    fn repair_requires_positive_evidence_of_a_missing_driver() {
        for problem in [CM_PROB_FAILED_INSTALL, CM_PROB_NOT_CONFIGURED] {
            assert!(missing_driver(CR_SUCCESS, DN_HAS_PROBLEM, problem));
            assert!(!missing_driver(CR_NO_SUCH_DEVNODE, DN_HAS_PROBLEM, problem));
            assert!(!missing_driver(
                CR_SUCCESS,
                DN_STARTED | DN_HAS_PROBLEM,
                problem
            ));
            assert!(!missing_driver(CR_SUCCESS, 0, problem));
        }
        assert!(!missing_driver(
            CR_SUCCESS,
            DN_HAS_PROBLEM,
            CM_PROB_REINSTALL
        ));
        assert!(refresh(true, None, true, || Ok(()), || Ok(true)).unwrap());
        assert!(refresh(false, Some("bad"), true, || panic!(), || panic!()).is_err());
        assert!(!refresh(false, Some("9.0.0.0"), true, || panic!(), || panic!()).unwrap());
    }
    #[test]
    fn automatic_setup_never_downgrades_or_guesses_unknown_versions() {
        for display in [false, true] {
            for invalid in [None, Some("8.1.6"), Some("8.1.6.9000.0"), Some("8.1.6.bad")] {
                assert!(refresh(display, invalid, false, || panic!(), || panic!()).is_err());
            }
            for version in ["8.1.6.8658", "8.1.7.0", "9.0.0.0"] {
                assert!(!refresh(display, Some(version), false, || panic!(), || panic!()).unwrap());
            }
        }
        assert!(!needs_setup(|p| Ok(p.health(Some("8.1.6.8658"), true))));
        for target in PACKAGES {
            assert!(needs_setup(|p| if p.instance == target.instance {
                Err(("open_device", ERROR_NOT_FOUND))
            } else {
                Ok(p.health(Some("9.0.0.0"), true))
            }));
            assert!(needs_setup(|p| Ok(p.health(
                Some(if p.instance == target.instance {
                    "7.9.6.8416"
                } else {
                    "8.1.6.8658"
                }),
                true
            ))));
        }
    }
    #[test]
    fn both_packages_are_checked_even_after_denial_and_quiet_never_prompts() {
        for quiet in [true, false] {
            for first in [true, false] {
                let mut seen = Vec::new();
                let mut messages = Vec::new();
                let result = check_packages(
                    quiet,
                    |p| {
                        seen.push(p.name);
                        if (p.instance == DISPLAY.instance) == first {
                            bail!("approval denied")
                        }
                        Ok(Install::Active)
                    },
                    |text| messages.push(text.to_owned()),
                );
                assert_eq!(seen, [DISPLAY.name, INPUT.name]);
                assert_eq!(result.is_err(), quiet);
                if quiet {
                    assert!(messages.is_empty())
                } else {
                    assert_eq!(messages.len(), 1);
                    assert!(messages[0].contains("approval denied"));
                }
            }
        }
        assert!(check_packages(true, |_| Ok(Install::Shared), |_| panic!()).is_ok());
        assert!(check_packages(true, |_| Ok(Install::RestartRequired), |_| panic!()).is_err());
        assert!(check_packages(false, |_| Ok(Install::Active), |_| panic!()).is_ok());
    }
    #[test]
    fn exact_hardware_and_verified_payload_only() {
        for package in [DISPLAY, INPUT] {
            let ids = wide(format!("test\0{}\0", package.hardware.to_uppercase()));
            assert!(matches_id(&ids, package.hardware));
            let folder = Path::new("missing-fixture");
            // A missing component must abort before either privileged Windows operation.
            let mut attempted = false;
            let failure = refresh(
                package.hardware == DISPLAY.hardware,
                Some("7.9.6.8416"),
                false,
                || verify(folder, package.inf),
                || {
                    attempted = true;
                    Ok(true)
                },
            );
            assert!(failure.is_err());
            assert!(!attempted);
            let unchanged = refresh(
                package.hardware == DISPLAY.hardware,
                Some("8.1.6.8658"),
                false,
                || verify(folder, package.inf),
                || panic!("must not rebind"),
            );
            assert!(!unchanged.unwrap());
            assert!(!matches_id(&ids, package.instance));
            assert!(!matches_id(&ids, "Root\\Rubylight"));
            assert!(!matches_id(
                &wide(format!("\0{}", package.hardware)),
                package.hardware
            ));
            assert!(matches_id(&wide(package.instance), package.instance));
        }
    }
}
