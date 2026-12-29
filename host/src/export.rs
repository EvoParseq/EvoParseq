//! One-shot UAC reader. Only the unelevated Settings process creates output files.
//! This channel is local, independent of the host service and never carries paths.
use super::{
    diagnostics::Role,
    log_export,
    platform::{self, check, wide, Descriptor, Handle},
};
use anyhow::{ensure, Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{Pipes::*, Threading::*},
    UI::{Shell::*, WindowsAndMessaging::SW_HIDE},
};

const ROLES: [Role; 2] = [Role::Media, Role::Broker];

fn endpoint(nonce: &str) -> Result<String> {
    ensure!(
        nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid export ID"
    );
    Ok(format!(r"\\.\pipe\EvoParseq.Logs.{nonce}"))
}

fn pin(root: &Path) -> Result<Handle> {
    // READ_CONTROL only. Do not call the installer's DACL setup or allow rename.
    unsafe {
        let dir = Handle::new(CreateFileW(
            wide(root).as_ptr(),
            READ_CONTROL | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        ))?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        check(GetFileInformationByHandle(dir.0, &mut info))?;
        ensure!(
            info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
                == FILE_ATTRIBUTE_DIRECTORY,
            "Invalid host directory"
        );
        platform::existing_directory_is_protected(dir.0)?;
        Ok(dir)
    }
}

fn open_log(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.nNumberOfLinks != 1
        || file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

fn transmit(root: &Path, mut pipe: impl Write) -> Result<()> {
    let _pin = pin(root)?;
    for role in ROLES {
        let bytes = log_export::snapshot_using(&root.join(role.filename()), open_log)?;
        pipe.write_all(&(bytes.len() as u32).to_le_bytes())?;
        pipe.write_all(&bytes)?;
    }
    Ok(())
}

fn connect(name: &str, pid: u32) -> Result<File> {
    // Never let the unelevated endpoint impersonate this elevated client.
    unsafe {
        let raw = CreateFileW(
            wide(name).as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
            null_mut(),
        );
        ensure!(
            raw != INVALID_HANDLE_VALUE,
            "Log export receiver unavailable"
        );
        let file = File::from_raw_handle(raw);
        let mut server = 0;
        check(GetNamedPipeServerProcessId(raw, &mut server))?;
        ensure!(pid != 0 && server == pid, "Unexpected log receiver");
        let process = Handle::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server))?;
        let mut image = vec![0u16; 32768];
        let mut len = image.len() as u32;
        check(QueryFullProcessImageNameW(
            process.0,
            0,
            image.as_mut_ptr(),
            &mut len,
        ))?;
        let expected = wide(std::env::current_exe()?);
        ensure!(
            image[..len as usize] == expected[..expected.len() - 1],
            "Log receiver must be the same tray executable"
        );
        // Keep even an empty log snapshot connected until the parent verifies our PID.
        let mut available = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            check(PeekNamedPipe(
                raw,
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            ))?;
            if available > 0 {
                break;
            }
            ensure!(Instant::now() < deadline, "Log receiver did not confirm");
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(file)
    }
}

pub fn send_logs(pid: &str, nonce: &str) -> Result<()> {
    let pipe = connect(&endpoint(nonce)?, pid.parse()?)?;
    transmit(&platform::system_profile()?.root, pipe)
}

fn listener(name: &str) -> Result<Handle> {
    let acl = Descriptor::new("D:P(A;;GA;;;BA)(A;;GA;;;SY)(A;;GA;;;OW)")?;
    Handle::new(unsafe {
        CreateNamedPipeW(
            wide(name).as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            1, // The reader waits for a one-byte acknowledgment before writing.
            65536,
            0,
            &acl.attributes(),
        )
    })
}

fn launch(nonce: &str) -> Result<Handle> {
    let exe = wide(platform::installed_executable()?.with_file_name("evoparseq-host-tray.exe"));
    let args = wide(format!("export-logs {} {nonce}", std::process::id()));
    let verb = wide("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        hwnd: null_mut(),
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: args.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    check(unsafe { ShellExecuteExW(&mut info) })
        .context("Log export requires administrator approval and the installed host.")?;
    Handle::new(info.hProcess)
}

const STALL: Duration = Duration::from_secs(10);
fn reader_status(process: &Handle, timeout: u32) -> Result<bool> {
    match unsafe { WaitForSingleObject(process.0, timeout) } {
        WAIT_TIMEOUT => Ok(false),
        WAIT_OBJECT_0 => {
            let mut code = 0;
            check(unsafe { GetExitCodeProcess(process.0, &mut code) })?;
            ensure!(code==0,"Could not read the protected host logs. Check the installation and log permissions.");
            Ok(true)
        }
        _ => anyhow::bail!("Cannot check the elevated log reader"),
    }
}

struct Receiver {
    pipe: Handle,
    deadline: Instant,
}
impl Receiver {
    fn new(pipe: Handle, process: &Handle) -> Result<Self> {
        let pid = unsafe { GetProcessId(process.0) };
        let deadline = Instant::now() + STALL;
        let mut client = 0;
        loop {
            unsafe {
                let _ = ConnectNamedPipe(pipe.0, null_mut());
                if GetNamedPipeClientProcessId(pipe.0, &mut client) != 0 && client != 0 {
                    break;
                }
            }
            ensure!(
                !reader_status(process, 0)? && Instant::now() < deadline,
                "Log reader did not connect"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        ensure!(client == pid, "Unexpected log reader");
        let mut written = 0;
        check(unsafe { WriteFile(pipe.0, [1u8].as_ptr(), 1, &mut written, null_mut()) })?;
        ensure!(
            written == 1,
            "Log reader could not accept the confirmation byte"
        );
        Ok(Self { pipe, deadline })
    }
}
impl Read for Receiver {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while Instant::now() < self.deadline {
            let mut n = 0;
            if unsafe {
                ReadFile(
                    self.pipe.0,
                    buf.as_mut_ptr(),
                    buf.len().min(65536) as u32,
                    &mut n,
                    null_mut(),
                )
            } != 0
            {
                if n > 0 {
                    self.deadline = Instant::now() + STALL;
                    return Ok(n as usize);
                }
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_NO_DATA as i32) {
                    return Err(err);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}
fn receive(mut pipe: impl Read) -> Result<[Vec<u8>; 2]> {
    let mut logs = [vec![], vec![]];
    for log in &mut logs {
        let mut header = [0; 4];
        pipe.read_exact(&mut header)?;
        let len = u32::from_le_bytes(header) as usize;
        ensure!(len <= log_export::MAX_PAIR, "Oversized log snapshot");
        log.resize(len, 0);
        pipe.read_exact(log)?;
    }
    ensure!(
        logs.iter().any(|b| !b.is_empty()),
        "No logs available. Enable logging and start a session."
    );
    Ok(logs)
}

fn save(downloads: &Path, logs: [Vec<u8>; 2]) -> Result<PathBuf> {
    let folder = downloads.join(format!(
        "EvoParseq-host-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis()
    ));
    std::fs::create_dir(&folder)?;
    for (role, data) in ROLES.into_iter().zip(logs) {
        if !data.is_empty() {
            log_export::save(&folder.join(role.filename()), &data)?;
        }
    }
    Ok(folder)
}

pub fn download() -> Result<PathBuf> {
    download_using(launch)
}

fn download_using(start: impl FnOnce(&str) -> Result<Handle>) -> Result<PathBuf> {
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    ensure!(
        unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) } >= 0,
        "Cannot initialize Windows Shell"
    );
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }
    let _apartment = Apartment;
    let nonce = evoparseq_core::signaling::session_id()?;
    let pipe = listener(&endpoint(&nonce)?)?;
    let process = start(&nonce)?;
    let result = receive(Receiver::new(pipe, &process)?);
    ensure!(reader_status(&process, 2000)?, "Log reader did not finish");
    let logs = result?;
    save(&platform::known_folder(&FOLDERID_Downloads)?, logs)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn unique() -> String {
        evoparseq_core::signaling::session_id().unwrap()
    }
    #[test]
    fn protected_fixture_round_trips_via_one_shot_pipe_without_changing_trust() {
        let downloads = std::env::temp_dir().join(unique());
        std::fs::create_dir(&downloads).unwrap();
        let source = downloads.join("protected");
        let guard = platform::protected_directory(&source, platform::PRIVATE_ACL).unwrap();
        let media = source.join(Role::Media.filename());
        let service = source.join(Role::Broker.filename());
        let previous = media.with_extension("previous.jsonl");
        let data = b"12345678\n".repeat(30000);
        std::fs::write(&previous, b"0\n").unwrap();
        std::fs::write(&media, &data).unwrap();
        std::fs::write(&service, b"service\n").unwrap();
        std::fs::write(source.join("private.json"), "never export").unwrap();
        let name = endpoint(&unique()).unwrap();
        let pipe = listener(&name).unwrap();
        let pid = std::process::id();
        let root = source.clone();
        let sender = std::thread::spawn(move || {
            let target = connect(&name, pid).unwrap();
            transmit(&root, target).unwrap();
        });
        let process = Handle::new(unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid)
        })
        .unwrap();
        assert!(!reader_status(&process, 0).unwrap());
        let mut reader = Receiver::new(pipe, &process).unwrap();
        let before = reader.deadline;
        let result = receive(&mut reader).unwrap();
        assert!(reader.deadline >= before);
        sender.join().unwrap();
        assert_eq!(result[0], [b"0\n".as_slice(), &data].concat());
        assert_eq!(result[1], b"service\n");
        let dest = save(&downloads, result).unwrap();
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 2);
        assert_eq!(
            std::fs::read(dest.join(Role::Broker.filename())).unwrap(),
            b"service\n"
        );
        assert_eq!(std::fs::read(&media).unwrap(), data);
        platform::existing_directory_is_protected(guard.0).unwrap();
        std::fs::hard_link(&media, source.join("alias")).unwrap();
        assert!(transmit(&source, io::sink()).is_err());
        drop(guard);
        std::fs::remove_dir_all(downloads).unwrap();
    }
    #[test]
    fn approval_denial_and_early_reader_exit_are_reported() {
        let error = download_using(|nonce| {
            assert!(endpoint(nonce).is_ok());
            anyhow::bail!("denied")
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "denied");
        use std::os::windows::io::IntoRawHandle;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--invalid-test-option")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert!(!child.wait().unwrap().success());
        let process = Handle::new(child.into_raw_handle()).unwrap();
        assert!(reader_status(&process, 0).is_err());
    }
    #[test]
    fn rejects_bad_endpoints_untrusted_directories_and_broken_transfers() {
        assert!(endpoint(&"x".repeat(32)).is_err());
        assert!(send_logs("1", "../other").is_err());
        assert!(send_logs("bad", &unique()).is_err());
        assert!(connect(&endpoint(&unique()).unwrap(), 0).is_err());
        let root = std::env::temp_dir().join(unique());
        std::fs::create_dir(&root).unwrap();
        assert!(pin(&root).is_err());
        std::fs::remove_dir(root).unwrap();
        assert!(receive(&[0u8; 8][..]).is_err());
        assert!(receive(&u32::MAX.to_le_bytes()[..]).is_err());
        assert!(receive(&[8, 0, 0, 0, 1][..]).is_err());
    }
}
