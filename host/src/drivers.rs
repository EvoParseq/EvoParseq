//! Interactive opt-in after MSI commit. Never import certificates or alter driver policy.
use super::platform::{self, check, wide};
use anyhow::{bail, ensure, Context, Result};
use std::{
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::*,
    Foundation::*,
    System::Threading::*,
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
fn selected(choice: &str) -> Result<&'static [Package]> {
    match choice {
        "display" => Ok(&[DISPLAY]),
        "input" => Ok(&[INPUT]),
        "both" => Ok(&[DISPLAY, INPUT]),
        _ => bail!("unknown driver selection"),
    }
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
pub(super) fn prompt(choice: &str) -> Result<()> {
    selected(choice)?;
    let exe = wide(platform::installed_executable()?);
    let args = wide(format!("installer drivers {choice}"));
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
            message("Host installed. Optional drivers require administrator approval. Reopen host setup to retry.");
            return Ok(());
        }
        let process = platform::Handle::new(info.hProcess)?;
        WaitForSingleObject(process.0, INFINITE);
    }
    Ok(())
}
pub(super) fn install(choice: &str) -> Result<()> {
    let exe = platform::installed_executable()?;
    let folder = exe.parent().context("missing program directory")?;
    let _pin = platform::protected_directory(folder, super::installer::PROGRAM_ACL)?;
    for package in selected(choice)? {
        match package.install(folder) {
            Ok(true) => message("Windows requires a restart to finish driver installation."),
            Ok(false) => {}
            Err(error) => {
                let name = package.name;
                message(&format!(
                    "{name} was not installed. Windows must approve the signed driver. Check the publisher and device policy, then retry from setup. The host remains installed.\n\n{error:#}"
                ));
            }
        }
    }
    Ok(())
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
impl Package {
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
    fn existing(self, list: &Devices, owner: Option<u32>) -> Result<Option<SP_DEVINFO_DATA>> {
        let mut index = 0;
        loop {
            let mut data = blank();
            // SAFETY: SetupAPI receives initialized structures and explicit buffer lengths.
            unsafe {
                if SetupDiEnumDeviceInfo(list.0, index, &mut data) == 0 {
                    if GetLastError() == ERROR_NO_MORE_ITEMS {
                        return Ok(None);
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
                    if self.accepts(owner, data.DevInst, &id) {
                        return Ok(Some(data));
                    }
                }
            }
        }
    }
    fn install(self, folder: &Path) -> Result<bool> {
        let list = self.devices()?;
        if self.existing(&list, None)?.is_some() {
            return Ok(false);
        }
        verify(folder, self.inf)?;
        let path = folder.join(self.inf);
        ensure!(path.is_file(), "Selected driver payload missing");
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
                0,
                &mut reboot,
            ) == 0
            {
                let error = std::io::Error::last_os_error();
                check(DiUninstallDevice(null_mut(), list.0, &data, 0, &mut reboot))
                    .context("driver rollback failed")?;
                return Err(error.into());
            }
        }
        Ok(reboot != 0)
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
        if let Some(data) = package.existing(&list, Some(node))? {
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
    fn explicit_selection_and_exact_hardware_only() {
        for (choice, n) in [("display", 1), ("input", 1), ("both", 2)] {
            assert_eq!(selected(choice).unwrap().len(), n);
        }
        for bad in ["", "all", "../input"] {
            assert!(selected(bad).is_err());
        }
        for package in [DISPLAY, INPUT] {
            let ids = wide(format!("test\0{}\0", package.hardware.to_uppercase()));
            assert!(matches_id(&ids, package.hardware));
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
