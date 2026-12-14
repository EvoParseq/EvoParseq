//! Documented Win32 ownership boundary; no media buffers cross this module.
use anyhow::{ensure, Context, Result};
use std::{
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{Com::CoTaskMemFree, SystemServices::ACCESS_ALLOWED_ACE_TYPE},
    UI::Shell::*,
};
pub const SERVICE: &str = "EvoParseqHost";
pub const PIPE: &str = r"\\.\pipe\EvoParseq.Host.Control.v1";
pub const PRIVATE_ACL: &str = "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
pub fn wide(value: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}
pub fn check(ok: i32) -> Result<()> {
    ensure!(ok != 0, "Windows API: {}", std::io::Error::last_os_error());
    Ok(())
}
pub struct Handle(pub HANDLE);
impl Handle {
    pub fn new(handle: HANDLE) -> Result<Self> {
        ensure!(
            !handle.is_null() && handle != INVALID_HANDLE_VALUE,
            "Windows handle: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self(handle))
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
pub struct Descriptor(pub PSECURITY_DESCRIPTOR);
impl Descriptor {
    pub fn new(sddl: &str) -> Result<Self> {
        unsafe {
            let mut p = null_mut();
            check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(sddl).as_ptr(),
                SDDL_REVISION_1,
                &mut p,
                null_mut(),
            ))?;
            Ok(Self(p))
        }
    }
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}
pub fn known_folder(id: &windows_sys::core::GUID) -> Result<PathBuf> {
    unsafe {
        let mut p = null_mut();
        let hr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT as _, null_mut(), &mut p);
        ensure!(hr >= 0, "Windows known folder: 0x{:08X}", hr as u32);
        struct Free(*mut u16);
        impl Drop for Free {
            fn drop(&mut self) {
                unsafe {
                    CoTaskMemFree(self.0.cast());
                }
            }
        }
        let _owned = Free(p);
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
            ensure!(len <= 32767, "Known folder path too long");
        }
        Ok(PathBuf::from(std::ffi::OsString::from_wide(
            std::slice::from_raw_parts(p, len),
        )))
    }
}
pub fn installed_executable() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramFiles)?
        .join(SERVICE)
        .join("evoparseq-host.exe"))
}
pub fn system_profile() -> Result<super::lifecycle::Profile> {
    Ok(super::lifecycle::Profile {
        root: known_folder(&FOLDERID_ProgramData)?.join(SERVICE),
    })
}
/// Pin a non-reparse directory without share-delete before taking its owner/DACL.
/// The already protected Known Folder is its only parent in production.
pub fn protected_directory(directory: &Path, sddl: &str) -> Result<Handle> {
    let descriptor = Descriptor::new(sddl)?;
    unsafe {
        let attributes = descriptor.attributes();
        let created = CreateDirectoryW(wide(directory).as_ptr(), &attributes);
        ensure!(
            created != 0 || GetLastError() == ERROR_ALREADY_EXISTS,
            "Cannot create protected host directory: {}",
            std::io::Error::last_os_error()
        );
        let pinned = Handle::new(CreateFileW(
            wide(directory).as_ptr(),
            READ_CONTROL | WRITE_DAC | WRITE_OWNER | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        ))?;
        let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
        check(GetFileInformationByHandleEx(
            pinned.0,
            FileAttributeTagInfo,
            (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        ))?;
        ensure!(
            info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
                && info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
            "Host directory must not be a reparse point"
        );
        if created == 0 {
            existing_directory_is_protected(pinned.0)?;
        }
        let mut owner = null_mut();
        let mut owner_defaulted = 0;
        check(GetSecurityDescriptorOwner(
            descriptor.0,
            &mut owner,
            &mut owner_defaulted,
        ))?;
        let mut present = 0;
        let mut dacl_defaulted = 0;
        let mut dacl = null_mut();
        check(GetSecurityDescriptorDacl(
            descriptor.0,
            &mut present,
            &mut dacl,
            &mut dacl_defaulted,
        ))?;
        ensure!(
            present != 0 && !dacl.is_null(),
            "Missing protected host DACL"
        );
        let error = SetSecurityInfo(
            pinned.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner,
            null_mut(),
            dacl,
            null(),
        );
        ensure!(
            error == ERROR_SUCCESS,
            "Cannot secure host directory: {error}"
        );
        Ok(pinned)
    }
}
pub fn install_binaries() -> Result<PathBuf> {
    let destination = installed_executable()?;
    let directory = destination.parent().context("Install directory missing")?;
    let source = std::env::current_exe()?;
    let source_directory = source.parent().context("Source directory missing")?;
    install_bundle(source_directory, directory)?;
    Ok(destination)
}
fn install_bundle(source_directory: &Path, directory: &Path) -> Result<()> {
    const BINARIES: [&str; 2] = ["evoparseq-host.exe", "evoparseq-host-tray.exe"];
    // Validate the complete bundle before changing the protected destination.
    for name in BINARIES {
        ensure!(
            source_directory.join(name).is_file(),
            "Extract both host executables before installing"
        );
    }
    let _pinned = protected_directory(
        directory,
        "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)",
    )?;
    for name in BINARIES {
        let input = source_directory.join(name);
        let temporary = directory.join(format!(
            "install-{}.exe",
            evoparseq_core::signaling::session_id()?
        ));
        let result: Result<()> = (|| {
            let mut input = std::fs::File::open(input)?;
            let mut output = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)?;
            std::io::copy(&mut input, &mut output)?;
            output.sync_all()?;
            drop(output);
            check(unsafe {
                MoveFileExW(
                    wide(&temporary).as_ptr(),
                    wide(directory.join(name)).as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result?;
    }
    Ok(())
}
pub fn atomic_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("Host data directory missing")?;
    let temporary = parent.join(format!(
        "state-{}.json",
        evoparseq_core::signaling::session_id()?
    ));
    let result: Result<()> = (|| {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec(value)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}
fn existing_directory_is_protected(handle: HANDLE) -> Result<()> {
    unsafe {
        let (mut owner, mut dacl, mut descriptor) = (null_mut(), null_mut(), null_mut());
        let error = GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        );
        ensure!(
            error == ERROR_SUCCESS,
            "Cannot verify existing host directory ownership: {error}"
        );
        let _owned = Descriptor(descriptor);
        ensure!(
            !owner.is_null()
                && (IsWellKnownSid(owner, WinLocalSystemSid) != 0
                    || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0),
            "Existing host directory is not owned by SYSTEM/Administrators"
        );
        let (mut control, mut revision) = (0, 0);
        check(GetSecurityDescriptorControl(
            descriptor,
            &mut control,
            &mut revision,
        ))?;
        ensure!(control&SE_DACL_PROTECTED!=0 && !dacl.is_null(),"Existing host directory lacks a protected DACL; refusing to trust pre-existing identity/config files");
        for index in 0..(*dacl).AceCount {
            let mut raw = null_mut();
            check(GetAce(dacl, index as u32, &mut raw))?;
            let header = &*raw.cast::<ACE_HEADER>();
            ensure!(
                u32::from(header.AceType) == ACCESS_ALLOWED_ACE_TYPE
                    && header.AceSize as usize >= std::mem::size_of::<ACCESS_ALLOWED_ACE>(),
                "Unsupported host directory ACL entry"
            );
            let ace = &*raw.cast::<ACCESS_ALLOWED_ACE>();
            ensure!(
                u32::from(ace.Header.AceType) == ACCESS_ALLOWED_ACE_TYPE,
                "Unsupported host directory ACL entry"
            );
            let sid = (&ace.SidStart as *const u32).cast_mut().cast();
            let administrator = IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0;
            let write = GENERIC_ALL
                | GENERIC_WRITE
                | WRITE_DAC
                | WRITE_OWNER
                | DELETE
                | FILE_WRITE_DATA
                | FILE_APPEND_DATA
                | FILE_WRITE_EA
                | FILE_WRITE_ATTRIBUTES
                | FILE_DELETE_CHILD;
            ensure!(administrator || ace.Mask&write==0,"Existing host directory is writable by non-administrators; refusing to trust its contents");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Threading::*;
    #[test]
    fn owned_events_and_known_folders_do_not_require_capture_profiles_or_elevation() {
        assert!(known_folder(&FOLDERID_ProgramFiles).unwrap().is_absolute());
        assert!(system_profile().unwrap().root.is_absolute());
        assert_eq!(
            wide("EvoParseq"),
            "EvoParseq\0".encode_utf16().collect::<Vec<_>>()
        );
        assert!(Handle::new(null_mut()).is_err());
        assert!(Handle::new(INVALID_HANDLE_VALUE).is_err());
        assert!(check(0).is_err());
        let descriptor = Descriptor::new("D:P(A;;GA;;;SY)(A;;0x00100000;;;AU)").unwrap();
        assert_eq!(descriptor.attributes().bInheritHandle, 0);
        let event =
            Handle::new(unsafe { CreateEventW(&descriptor.attributes(), 1, 0, null()) }).unwrap();
        assert_eq!(unsafe { WaitForSingleObject(event.0, 0) }, WAIT_TIMEOUT);
        check(unsafe { SetEvent(event.0) }).unwrap();
        assert_eq!(unsafe { WaitForSingleObject(event.0, 0) }, WAIT_OBJECT_0);
        assert!(Descriptor::new("bad descriptor").is_err());
        assert_eq!(
            installed_executable().unwrap().file_name().unwrap(),
            "evoparseq-host.exe"
        );
        let root = std::env::temp_dir().join(format!(
            "evo-atomic-state-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("state.json");
        atomic_json(&path, &serde_json::json!({"fixture":1})).unwrap();
        atomic_json(&path, &serde_json::json!({"fixture":2})).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap()
                ["fixture"],
            2
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}

#[cfg(test)]
mod directory_tests {
    use super::*;
    #[test]
    fn protected_data_directory_is_pinned_and_untrusted_existing_contents_are_rejected() {
        let root = std::env::temp_dir().join(format!(
            "evo-protected-profile-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        let pinned = protected_directory(&root, PRIVATE_ACL).unwrap();
        existing_directory_is_protected(pinned.0).unwrap();
        drop(pinned);
        let repeated = protected_directory(&root, PRIVATE_ACL).unwrap();
        drop(repeated);
        std::fs::remove_dir(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert!(protected_directory(&root, PRIVATE_ACL).is_err());
        std::fs::remove_dir(&root).unwrap();
        let descriptor =
            Descriptor::new("O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GW;;;AU)").unwrap();
        check(unsafe { CreateDirectoryW(wide(&root).as_ptr(), &descriptor.attributes()) }).unwrap();
        assert!(
            protected_directory(&root, PRIVATE_ACL).is_err(),
            "pre-existing writable data must never become trusted simply by fixing its ACL"
        );
        std::fs::remove_dir(root).unwrap();
    }
}

#[cfg(test)]
mod bundle_tests {
    use super::*;
    #[test]
    fn complete_bundle_is_atomically_replaced_without_using_real_installation_paths() {
        let root = std::env::temp_dir().join(format!(
            "evo-bundle-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        let source = root.join("source");
        let destination = root.join("protected-destination");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&source).unwrap();
        assert!(install_bundle(&source, &destination).is_err());
        assert!(!destination.exists());
        let names = ["evoparseq-host.exe", "evoparseq-host-tray.exe"];
        std::fs::write(source.join(names[0]), b"synthetic host, never executed").unwrap();
        assert!(install_bundle(&source, &destination).is_err());
        assert!(!destination.exists());
        std::fs::write(source.join(names[1]), b"synthetic tray, never executed").unwrap();
        install_bundle(&source, &destination).unwrap();
        for name in names {
            assert_eq!(
                std::fs::read(source.join(name)).unwrap(),
                std::fs::read(destination.join(name)).unwrap()
            );
        }
        std::fs::write(source.join(names[0]), b"updated synthetic host").unwrap();
        install_bundle(&source, &destination).unwrap();
        assert_eq!(
            std::fs::read(destination.join(names[0])).unwrap(),
            b"updated synthetic host"
        );
        assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 2);
        for name in names {
            std::fs::remove_file(source.join(name)).unwrap();
            std::fs::remove_file(destination.join(name)).unwrap();
        }
        std::fs::remove_dir(source).unwrap();
        std::fs::remove_dir(destination).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
