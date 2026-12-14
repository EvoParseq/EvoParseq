//! SCM child ownership. A SYSTEM worker owns media in the active console
//! session; the tray is launched with the actual permitted user's primary token.
use super::platform::{check, wide, Descriptor, Handle};
use anyhow::{ensure, Result};
use std::{
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::*,
    System::{Environment::*, JobObjects::*, RemoteDesktop::*, Threading::*},
};
pub struct Child {
    pub pid: u32,
    pub session: u32,
    process: Handle,
    job: Option<Handle>,
    stop: Handle,
    stopped: bool,
}
impl Child {
    pub fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT }
    }
    pub fn exit_code(&self) -> Option<u32> {
        let mut code = 0;
        if unsafe { GetExitCodeProcess(self.process.0, &mut code) } != 0
            && code != STILL_ACTIVE as u32
        {
            Some(code)
        } else {
            None
        }
    }
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        unsafe {
            let _ = SetEvent(self.stop.0);
            let _ = WaitForSingleObject(self.process.0, 10_000);
        }
        // If graceful cleanup was impossible, kill-on-close contains the child.
        self.job.take();
    }
}
impl Drop for Child {
    fn drop(&mut self) {
        self.stop();
    }
}
pub fn system(session: u32, executable: &Path) -> Result<Child> {
    unsafe {
        ensure!(
            super::ipc::current_sid()? == "S-1-5-18",
            "Host media worker must be launched by LocalSystem service"
        );
        let mut source = null_mut();
        check(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut source,
        ))?;
        let source = Handle::new(source)?;
        let mut primary = null_mut();
        check(DuplicateTokenEx(
            source.0,
            TOKEN_ALL_ACCESS,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        ))?;
        let primary = Handle::new(primary)?;
        check(SetTokenInformation(
            primary.0,
            TokenSessionId,
            (&session as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        ))?;
        spawn(primary.0, session, executable, true, None)
    }
}
pub fn tray(session: u32, executable: &Path, owner: &str) -> Result<Option<Child>> {
    unsafe {
        let mut token = null_mut();
        if WTSQueryUserToken(session, &mut token) == 0 {
            return Ok(None);
        }
        let token = Handle::new(token)?;
        if super::ipc::sid_of_token(token.0)? != owner {
            return Ok(None);
        }
        Ok(Some(spawn(
            token.0,
            session,
            executable,
            false,
            Some(owner),
        )?))
    }
}
unsafe fn spawn(
    token: HANDLE,
    session: u32,
    executable: &Path,
    worker: bool,
    owner: Option<&str>,
) -> Result<Child> {
    let event = format!(
        "Global\\EvoParseq.Host.Stop.{}",
        evoparseq_core::signaling::session_id()?
    );
    let acl = owner.map_or_else(
        || "D:P(A;;GA;;;SY)".into(),
        |sid| format!("D:P(A;;GA;;;SY)(A;;0x00100000;;;{sid})"),
    );
    let descriptor = Descriptor::new(&acl)?;
    let stop = Handle::new(CreateEventW(
        &descriptor.attributes(),
        1,
        0,
        wide(&event).as_ptr(),
    ))?;
    ensure!(
        GetLastError() != ERROR_ALREADY_EXISTS,
        "Worker stop event must be fresh"
    );
    let job = Handle::new(CreateJobObjectW(null(), null()))?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    check(SetInformationJobObject(
        job.0,
        JobObjectExtendedLimitInformation,
        (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
        std::mem::size_of_val(&limits) as u32,
    ))?;
    let mut environment = null_mut();
    check(CreateEnvironmentBlock(&mut environment, token, 0))?;
    struct Environment(*mut std::ffi::c_void);
    impl Drop for Environment {
        fn drop(&mut self) {
            unsafe {
                DestroyEnvironmentBlock(self.0);
            }
        }
    }
    let _environment = Environment(environment);
    let mut desktop = wide("winsta0\\default");
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop.as_mut_ptr(),
        ..Default::default()
    };
    let command = if worker {
        super::lifecycle::worker_command(executable, &event)?
    } else {
        super::lifecycle::validate_event_name(&event)?;
        format!(
            "\"{}\" {event}",
            executable
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("Invalid tray path"))?
        )
    };
    let mut command = wide(command);
    let mut info = PROCESS_INFORMATION::default();
    check(CreateProcessAsUserW(
        token,
        wide(executable).as_ptr(),
        command.as_mut_ptr(),
        null(),
        null(),
        0,
        CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
        environment,
        wide(
            executable
                .parent()
                .ok_or_else(|| anyhow::anyhow!("Worker executable directory missing"))?,
        )
        .as_ptr(),
        &startup,
        &mut info,
    ))?;
    let process = Handle::new(info.hProcess)?;
    let thread = Handle::new(info.hThread)?;
    if AssignProcessToJobObject(job.0, process.0) == 0 {
        let error = std::io::Error::last_os_error();
        let _ = TerminateProcess(process.0, 1);
        anyhow::bail!("Cannot contain service child: {error}");
    }
    let child = Child {
        pid: info.dwProcessId,
        session,
        process,
        job: Some(job),
        stop,
        stopped: false,
    };
    ensure!(
        ResumeThread(thread.0) != u32::MAX,
        "Cannot start contained service child: {}",
        std::io::Error::last_os_error()
    );
    Ok(child)
}

pub fn user_epoch(session: u32, owner: &str) -> Result<Option<u64>> {
    unsafe {
        let mut raw = null_mut();
        if WTSQueryUserToken(session, &mut raw) == 0 {
            return Ok(None);
        }
        let token = Handle::new(raw)?;
        if super::ipc::sid_of_token(token.0)? != owner {
            return Ok(None);
        }
        let mut statistics = TOKEN_STATISTICS::default();
        let mut needed = 0;
        check(GetTokenInformation(
            token.0,
            TokenStatistics,
            (&mut statistics as *mut TOKEN_STATISTICS).cast(),
            std::mem::size_of_val(&statistics) as u32,
            &mut needed,
        ))?;
        Ok(Some(
            (u64::from(statistics.AuthenticationId.HighPart as u32) << 32)
                | u64::from(statistics.AuthenticationId.LowPart),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn system_worker_requires_a_real_service_identity_before_any_launch() {
        if super::super::ipc::current_sid().unwrap() != "S-1-5-18" {
            assert!(system(1, Path::new(r"C:\untrusted-fixture.exe")).is_err());
        }
        // Invalid session cannot yield a tray or a user epoch; this does not
        // inspect a real user's credentials or start a process.
        assert!(
            tray(u32::MAX, Path::new(r"C:\untrusted-fixture.exe"), "S-1-5-18")
                .unwrap()
                .is_none()
        );
        assert!(user_epoch(u32::MAX, "S-1-5-18").unwrap().is_none());
    }
}
