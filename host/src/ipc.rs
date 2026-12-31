//! Local message-mode named pipe. Both ends authenticate OS identities: owner
//! SID/admin on the server, current SCM service PID on the client. No TCP listener.
use super::{
    controller::{Reply, Request, MAX_MESSAGE},
    platform::{self, check, wide, Descriptor, Handle},
};
use anyhow::{ensure, Result};
use std::{
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{Pipes::*, Threading::*},
};

struct Local(*mut std::ffi::c_void);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}
fn sid_string(sid: PSID) -> Result<String> {
    unsafe {
        let mut p = null_mut();
        check(ConvertSidToStringSidW(sid, &mut p))?;
        let _owned = Local(p.cast());
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
            ensure!(len <= 256, "SID exceeds limit");
        }
        Ok(String::from_utf16(std::slice::from_raw_parts(p, len))?)
    }
}
pub fn validate_sid(value: &str) -> Result<()> {
    unsafe {
        ensure!(value.len() <= 256, "Owner SID exceeds limit");
        let mut sid = null_mut();
        check(ConvertStringSidToSidW(wide(value).as_ptr(), &mut sid))?;
        let _owned = Local(sid);
        ensure!(sid_string(sid)? == value, "Noncanonical owner SID");
        Ok(())
    }
}
pub(crate) fn sid_of_token(token: HANDLE) -> Result<String> {
    unsafe {
        let mut bytes = 0;
        let _ = GetTokenInformation(token, TokenUser, null_mut(), 0, &mut bytes);
        ensure!(bytes > 0 && bytes <= 4096, "Invalid token-user size");
        let mut storage = vec![0usize; (bytes as usize).div_ceil(std::mem::size_of::<usize>())];
        check(GetTokenInformation(
            token,
            TokenUser,
            storage.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        ))?;
        sid_string((*(storage.as_ptr().cast::<TOKEN_USER>())).User.Sid)
    }
}
pub fn current_sid() -> Result<String> {
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        sid_of_token(Handle::new(token)?.0)
    }
}
fn member_admin(token: HANDLE) -> Result<bool> {
    unsafe {
        let mut sid = null_mut();
        check(ConvertStringSidToSidW(
            wide("S-1-5-32-544").as_ptr(),
            &mut sid,
        ))?;
        let _owned = Local(sid);
        let mut member = 0;
        check(CheckTokenMembership(token, sid, &mut member))?;
        Ok(member != 0)
    }
}
fn authorized(actual: &str, owner: &str, admin: bool) -> bool {
    actual == owner || actual == "S-1-5-18" || admin
}
pub struct Client {
    pub sid: String,
    pub pid: u32,
}
fn authenticate(pipe: HANDLE, owner: &str) -> Result<Client> {
    unsafe {
        check(ImpersonateNamedPipeClient(pipe))?;
        struct Revert;
        impl Drop for Revert {
            fn drop(&mut self) {
                if unsafe { RevertToSelf() } == 0 {
                    std::process::abort();
                }
            }
        }
        let _revert = Revert;
        let mut token = null_mut();
        check(OpenThreadToken(
            GetCurrentThread(),
            TOKEN_QUERY,
            1,
            &mut token,
        ))?;
        let token = Handle::new(token)?;
        let sid = sid_of_token(token.0)?;
        ensure!(
            authorized(&sid, owner, member_admin(token.0)?),
            "Host controller is not authorized"
        );
        let mut pid = 0;
        check(GetNamedPipeClientProcessId(pipe, &mut pid))?;
        Ok(Client { sid, pid })
    }
}
fn write(pipe: HANDLE, bytes: &[u8]) -> Result<()> {
    unsafe {
        ensure!(bytes.len() <= MAX_MESSAGE, "Host message exceeds limit");
        let mut written = 0;
        check(WriteFile(
            pipe,
            bytes.as_ptr(),
            bytes.len() as u32,
            &mut written,
            null_mut(),
        ))?;
        ensure!(written as usize == bytes.len(), "Incomplete host message");
        Ok(())
    }
}
fn read(pipe: HANDLE) -> Result<Option<Vec<u8>>> {
    unsafe {
        let mut bytes = vec![0u8; MAX_MESSAGE];
        let mut received = 0;
        if ReadFile(
            pipe,
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            &mut received,
            null_mut(),
        ) == 0
        {
            let error = GetLastError();
            if error == ERROR_NO_DATA || error == ERROR_PIPE_LISTENING {
                return Ok(None);
            }
            anyhow::bail!("Host message read failed: {error}");
        }
        ensure!(received > 0, "Empty host message");
        bytes.truncate(received as usize);
        Ok(Some(bytes))
    }
}
fn call_using(
    endpoint: &str,
    request: &Request,
    timeout: Duration,
    expected_pid: impl FnOnce() -> Result<u32>,
) -> Result<Reply> {
    let deadline = Instant::now() + timeout;
    let pipe = loop {
        let raw = unsafe {
            CreateFileW(
                wide(endpoint).as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if raw != INVALID_HANDLE_VALUE && !raw.is_null() {
            break Handle::new(raw)?;
        }
        let error = unsafe { GetLastError() };
        ensure!(
            error == ERROR_PIPE_BUSY && Instant::now() < deadline,
            "Host controller pipe unavailable: {error}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut server = 0;
    check(unsafe { GetNamedPipeServerProcessId(pipe.0, &mut server) })?;
    ensure!(
        server == expected_pid()?,
        "Host control server is not the active Windows service"
    );
    let mode = PIPE_READMODE_MESSAGE | PIPE_NOWAIT;
    check(unsafe { SetNamedPipeHandleState(pipe.0, &mode, null(), null()) })?;
    write(pipe.0, &serde_json::to_vec(request)?)?;

    loop {
        if let Some(bytes) = read(pipe.0)? {
            let reply: Reply = serde_json::from_slice(&bytes)?;
            ensure!(reply.version == 1, "Unsupported host controller reply");
            return Ok(reply);
        }
        ensure!(
            Instant::now() < deadline,
            "Host controller response timed out"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
pub fn call(request: &Request, timeout: Duration) -> Result<Reply> {
    call_using(platform::PIPE, request, timeout, super::service::pid)
}
fn listen_using(
    endpoint: &str,
    owner: &str,
    shutdown: Arc<AtomicBool>,
    mut handle: impl FnMut(Client, Request) -> Reply,
) -> Result<()> {
    validate_sid(owner)?;
    let descriptor = Descriptor::new(&format!(
        "D:P(A;;GA;;;SY)(A;;GRGW;;;BA)(A;;GRGW;;;{owner})S:(ML;;NW;;;ME)"
    ))?;
    let attributes = descriptor.attributes();
    let pipe = Handle::new(unsafe {
        CreateNamedPipeW(
            wide(endpoint).as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            MAX_MESSAGE as u32,
            MAX_MESSAGE as u32,
            0,
            &attributes,
        )
    })?;
    while !shutdown.load(Ordering::Acquire) {
        let _ = unsafe { ConnectNamedPipe(pipe.0, null_mut()) };
        let mut client = 0;
        if unsafe { GetNamedPipeClientProcessId(pipe.0, &mut client) } == 0 {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !shutdown.load(Ordering::Acquire) && Instant::now() < deadline {
            match read(pipe.0) {
                Ok(Some(bytes)) => {
                    if let Ok(client) = authenticate(pipe.0, owner) {
                        if let Ok(request) = serde_json::from_slice::<Request>(&bytes) {
                            let reply = handle(client, request);
                            let _ = write(pipe.0, &serde_json::to_vec(&reply)?);
                            // The client must consume the reply before disconnect.
                            // Poll its disconnect for a bounded period, never FlushFileBuffers.
                            while !shutdown.load(Ordering::Acquire) && Instant::now() < deadline {
                                if read(pipe.0).is_err() {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(10));
                            }
                        }
                    }
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = unsafe { DisconnectNamedPipe(pipe.0) };
    }
    Ok(())
}
pub fn listen(
    owner: &str,
    shutdown: Arc<AtomicBool>,
    handle: impl FnMut(Client, Request) -> Reply,
) -> Result<()> {
    listen_using(platform::PIPE, owner, shutdown, handle)
}
pub fn validate_owner(value: &str) -> Result<()> {
    validate_sid(value)?;
    unsafe {
        let mut sid = null_mut();
        check(ConvertStringSidToSidW(wide(value).as_ptr(), &mut sid))?;
        let _owned = Local(sid);
        let (mut name_len, mut domain_len, mut kind) = (0, 0, 0);
        let _ = LookupAccountSidW(
            null(),
            sid,
            null_mut(),
            &mut name_len,
            null_mut(),
            &mut domain_len,
            &mut kind,
        );
        ensure!(
            name_len > 0 && name_len <= 1024 && domain_len <= 1024,
            "Host owner must be a resolvable local/domain user"
        );
        let mut name = vec![0u16; name_len as usize];
        let mut domain = vec![0u16; domain_len.max(1) as usize];
        check(LookupAccountSidW(
            null(),
            sid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        ))?;
        ensure!(
            kind == SidTypeUser,
            "Host controller must be a user account, not a group or well-known identity"
        );
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use evoparseq_core::host_status::Signaling;
    #[test]
    fn identity_policy_rejects_ambient_clients_and_invalid_sids() {
        let sid = current_sid().unwrap();
        validate_sid(&sid).unwrap();
        assert!(authorized(&sid, &sid, false));
        assert!(authorized("different", &sid, true));
        assert!(!authorized("different", &sid, false));
        for invalid in ["S-1-bad", "S-1-5-18);(A;;GA;;;WD)", ""] {
            assert!(validate_sid(invalid).is_err());
        }
    }
    #[test]
    fn real_local_pipe_authenticates_the_server_and_owner_before_public_control() {
        let endpoint = format!(
            r"\\.\pipe\EvoParseq.Test.{}",
            evoparseq_core::signaling::session_id().unwrap()
        );
        let owner = current_sid().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = stop.clone();
        let ep = endpoint.clone();
        let server = std::thread::spawn(move || {
            listen_using(&ep, &owner, shutdown, |_, _| Reply {
                product_version: evoparseq_core::updates::version().into(),
                version: 1,
                signaling: Signaling::Connected,
                session_active: false,
                configured: true,
                desired: true,
                startup: Some(false),
                diagnostics: Some(false),
                spectator: Some(false),
                port_mapping: Some(false),
                known: true,
                public_key: "public fixture".into(),
                peer: String::new(),
                error: None,
            })
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let reply = loop {
            match call_using(
                &endpoint,
                &Request::Status {},
                Duration::from_secs(1),
                || Ok(std::process::id()),
            ) {
                Ok(reply) => break reply,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("fixture pipe failed: {e}"),
            }
        };
        assert_eq!(reply.public_key, "public fixture");
        assert_eq!(reply.label(), "Nostr connected · Ready");
        assert!(call_using(
            &endpoint,
            &Request::Pair {
                key: "never sent".into()
            },
            Duration::from_secs(1),
            || Ok(0)
        )
        .is_err());
        stop.store(true, Ordering::Release);
        server.join().unwrap().unwrap();
    }
}
