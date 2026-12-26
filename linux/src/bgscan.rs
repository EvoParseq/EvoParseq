//! Linux-only wpa_supplicant guard. The independent watcher owns both the
//! D-Bus write and its undo. EOF on its private socket covers client crashes.
mod bus;
mod lease;
mod location;
mod manager;
#[cfg(test)]
mod tests;

use crate::{gui::platform, network::ScanSupport};
use anyhow::{Result, ensure};
use bus::Bus;
use iced::futures::StreamExt;
use lease::Journal;
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv6Addr},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream as Socket,
    time::timeout,
};

pub const COMMAND: &str = "--wifi-scan-guard";
const LIMIT: Duration = Duration::from_secs(3);
pub const RESTORE_ERROR: i32 = 2;
pub const RESTORE_TIMEOUT: i32 = 3;
pub const BOTH_FAILED: i32 = 4;
#[derive(Debug)]
pub struct RestoreFailed {
    session_error: Option<anyhow::Error>,
}
impl std::fmt::Display for RestoreFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.session_error.is_some() {
            f.write_str("Wi-Fi session and restoration failed")
        } else {
            f.write_str("Wi-Fi session ended but restoration failed")
        }
    }
}
pub fn exit_status(error: &anyhow::Error) -> i32 {
    match error.downcast_ref::<RestoreFailed>() {
        None => 1,
        Some(e) if e.session_error.is_some() => BOTH_FAILED,
        Some(_) if error.is::<tokio::time::error::Elapsed>() => RESTORE_TIMEOUT,
        Some(_) => RESTORE_ERROR,
    }
}

fn path() -> Result<PathBuf> {
    Ok(platform::data_directory()?.join("wifi-scan-undo.json"))
}

fn log(status: &'static str) {
    if crate::event_log::enabled() {
        crate::event_log::record(
            "INFO",
            "linux_wifi_guard",
            serde_json::json!({"status":status}),
        );
    }
}

// Only the separate guard process sets this. No logger thread or shutdown
// handshake is needed, even if the UI has already closed its end of the pipe.
static HELPER_LOG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn helper_log(status: &'static str) -> bool {
    HELPER_LOG
        .get()
        .is_some_and(|path| append_status(path, status).is_ok())
}

fn append_status(path: &Path, status: &'static str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let line =
        crate::event_log::helper_line("linux_wifi_guard", serde_json::json!({"status":status}))?;
    let open = || {
        std::fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    };
    let mut file = match open() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The UI can be between rename and create_new during rotation.
            std::thread::sleep(Duration::from_millis(5));
            open()?
        }
        result => result?,
    };
    ensure!(file.metadata()?.is_file(), "Invalid log file");
    ensure!(
        file.write(&line)? == line.len(),
        "Incomplete guard log record"
    );
    Ok(())
}

pub async fn probe() -> ScanSupport {
    let (wifi, location) = tokio::join!(probe_wifi(), location::available());
    wifi.with_location(location)
}

async fn probe_wifi() -> ScanSupport {
    let direct = match timeout(LIMIT, async { Bus::connect().await?.probe().await }).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => bus::failure(&e),
        Err(_) => ScanSupport::Unavailable,
    };
    if direct != ScanSupport::Compatible
        && matches!(timeout(LIMIT, manager::available()).await, Ok(Ok(())))
    {
        return ScanSupport::Managed;
    }
    direct
}

fn command(flatpak: bool, exe: &Path) -> Command {
    let mut cmd = if flatpak {
        // A sibling sandbox survives teardown of the UI sandbox. Never use
        // --host, --latest-version or --watch-bus.
        let mut cmd = Command::new("/usr/bin/flatpak-spawn");
        cmd.arg("/app/bin/evoparseq-linux");
        cmd
    } else {
        Command::new(exe)
    };
    cmd.arg(COMMAND);
    if let Some(path) = crate::event_log::enabled_path() {
        cmd.arg(path);
    }
    cmd
}

pub struct Guard {
    managed: bool,
    pending: bool,
    worker: Option<(Child, UnixStream)>,
    confirmed: bool,
}

impl Guard {
    // Called on the receiver thread before signaling, never on a frame deadline.
    pub async fn prepare() -> Result<Option<Self>> {
        if !probe_wifi().await.reconnect() {
            return Ok(None);
        }
        let exe = std::env::current_exe()?;
        let pair = spawn(
            command(Path::new("/.flatpak-info").exists(), &exe),
            Ipv6Addr::UNSPECIFIED.into(),
        )?;
        let mut channel = Socket::from_std(pair.1.try_clone()?)?;
        let guard = Self {
            managed: true,
            pending: false,
            worker: Some(pair),
            confirmed: true,
        };
        ensure!(
            timeout(Duration::from_secs(50), channel.read_u8()).await?? == 1,
            "Wi-Fi preparation failed"
        );
        Ok(Some(guard))
    }
    pub fn new(enabled: bool) -> Self {
        Self {
            managed: false,
            pending: enabled,
            worker: None,
            confirmed: false,
        }
    }

    // Only on the existing GUI tick. No D-Bus calls in the UI or media loops.
    pub fn update(&mut self, local: Option<IpAddr>) {
        if self.pending
            && let Some(ip) = local
        {
            self.pending = false;
            if evoparseq_core::wifi_interface(ip).is_none() {
                log("no_wifi_route");
                return;
            }
            let started = std::env::current_exe()
                .and_then(|exe| spawn(command(Path::new("/.flatpak-info").exists(), &exe), ip));
            match started {
                Ok(pair) => self.worker = Some(pair),
                Err(_) => log("helper_unavailable"),
            }
        }
        if let Some((child, channel)) = &mut self.worker {
            if !self.confirmed {
                let mut status = [0];
                if let Ok(1) = channel.read(&mut status) {
                    self.confirmed = true;
                    if status[0] == 0 {
                        log("access_denied");
                    }
                }
            }
            if let Ok(Some(exit)) = child.try_wait() {
                self.worker = None;
                log(if exit.success() {
                    "inactive"
                } else {
                    "unavailable"
                });
                if !exit.success() {
                    recover_pending();
                }
            }
        }
    }
}

fn spawn(mut cmd: Command, ip: IpAddr) -> std::io::Result<(Child, UnixStream)> {
    let (mut owner, peer) = UnixStream::pair()?;
    let address = match ip {
        IpAddr::V4(a) => a.to_ipv6_mapped(),
        IpAddr::V6(a) => a,
    };
    owner.write_all(&address.octets())?;
    owner.set_nonblocking(true)?;
    let child = cmd
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok((child, owner))
}

fn read_report(mut socket: UnixStream) -> Option<u8> {
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .ok()?;
    socket.set_nonblocking(false).ok()?;
    let mut byte = [0];
    socket.read_exact(&mut byte).ok()?;
    // Cancellation may leave the initial readiness byte unread.
    if byte[0] <= 1 {
        socket.read_exact(&mut byte).ok()?;
    }
    Some(byte[0])
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some((mut child, channel)) = self.worker.take() {
            // EOF starts restoration. Keep only the read half open for the
            // NetworkManager result. Fall back to closing on shutdown failure.
            let report = if self.managed && channel.shutdown(std::net::Shutdown::Write).is_ok() {
                Some(channel)
            } else {
                drop(channel);
                None
            };
            let managed = self.managed;
            let _ = std::thread::Builder::new()
                .name("wifi-restore".into())
                .spawn(move || {
                    let exit = child.wait();
                    let outcome = report.and_then(read_report);
                    match exit {
                        Ok(status) if managed && status.success() => manager::fallback(outcome),
                        Ok(status) if status.code() == Some(1) && outcome.is_some() => {
                            log("network_manager_session_failed");
                            manager::fallback(outcome);
                        }
                        Ok(status) if status.success() => log("finished"),
                        Ok(status) if status.code() == Some(RESTORE_ERROR) => {
                            log("network_manager_restore_failed")
                        }
                        Ok(status) if status.code() == Some(RESTORE_TIMEOUT) => {
                            log("network_manager_restore_timeout")
                        }
                        Ok(status) if status.code() == Some(BOTH_FAILED) => {
                            log("network_manager_session_and_restore_failed")
                        }
                        _ => {
                            log("check_restore");
                            recover_pending();
                        }
                    }
                });
        }
    }
}

fn run(f: impl Future<Output = Result<()>>) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(f)
}

pub fn helper() -> Result<()> {
    if let Some(path) = std::env::args_os().nth(2) {
        let _ = HELPER_LOG.set(path.into());
    }
    serve(evoparseq_core::wifi_interface)
}

fn serve(resolve: impl FnOnce(IpAddr) -> Option<String>) -> Result<()> {
    let input = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    input.set_nonblocking(true)?;
    run(async {
        let mut channel = Socket::from_std(input)?;
        let mut bytes = [0; 16];
        timeout(LIMIT, channel.read_exact(&mut bytes)).await??;
        let ip = Ipv6Addr::from(bytes).to_canonical();
        if ip == IpAddr::V6(Ipv6Addr::UNSPECIFIED) {
            let _lock = Journal::lock(&path()?)?;
            return manager::supervise(&mut channel).await;
        }
        let name = resolve(ip).ok_or_else(|| anyhow::anyhow!("No Wi-Fi route"))?;
        let location = location::pause().await;
        let result = direct(&name, &mut channel).await;
        if result.is_err() {
            helper_log("supplicant_session_unavailable");
        }
        keep_location(&mut channel, location.is_some(), result).await
    })
}

async fn direct(name: &str, channel: &mut Socket) -> Result<()> {
    let mut journal = Journal::lock(&path()?)?;
    let bus = timeout(LIMIT, Bus::connect()).await??;
    let result = supervise(&bus, &mut journal, name, channel).await;
    if result.is_err() && journal.pending()? {
        let fresh = timeout(LIMIT, Bus::connect()).await??;
        timeout(LIMIT, journal.restore(&fresh)).await??;
    }
    result
}

// Keep the independent location lease until EOF even if Wi-Fi control
// is denied or the supplicant association changes during the session.
async fn keep_location(channel: &mut Socket, active: bool, result: Result<()>) -> Result<()> {
    if active {
        if matches!(channel.try_read(&mut [0]),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock) {
            channel.write_all(&[2]).await?;
            channel.read(&mut [0]).await?;
        }
    } else if let Err(e) = &result
        && bus::failure(e) == ScanSupport::Denied
    {
        let _ = channel.try_write(&[0]);
    }
    result
}

// A simultaneous loss of both processes can leave a pending undo. Only the
// owner of the file lock may recover it, including on the next launch.
pub fn recover_pending() {
    let Ok(file) = path() else { return };
    location::recover_pending(&file);
    if !file.metadata().is_ok_and(|m| m.len() > 0) {
        return;
    }
    let _ = start_recovery(file);
}

fn start_recovery(file: PathBuf) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("wifi-recovery".into())
        .spawn(move || {
            let Ok(mut journal) = Journal::lock(&file) else {
                return;
            };
            let result = run(async {
                let bus = timeout(LIMIT, Bus::connect()).await??;
                timeout(LIMIT, journal.restore(&bus)).await??;
                Ok(())
            });
            log(if result.is_ok() {
                "recovered"
            } else {
                "recovery_pending"
            });
        })
}

async fn supervise(
    bus: &Bus,
    journal: &mut Journal,
    name: &str,
    channel: &mut Socket,
) -> Result<()> {
    timeout(LIMIT, journal.restore(bus)).await??;
    let result = hold(bus, journal, name, channel).await;
    // Even a lost Set reply can mean that the change took effect.
    timeout(LIMIT, journal.restore(bus)).await??;
    result
}

async fn hold(bus: &Bus, journal: &mut Journal, name: &str, channel: &mut Socket) -> Result<()> {
    let (interface, network, mut changes) = timeout(LIMIT, async {
        let interface = bus.interface(name).await?;
        let changes = bus.watch(interface.as_str()).await?;
        let network = bus.current(interface.as_str()).await?;
        ensure!(
            matches!(channel.try_read(&mut [0]),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock),
            "Session already ended"
        );
        journal
            .pause(bus, interface.as_str(), network.as_str())
            .await?;
        helper_log("paused");
        Ok::<_, anyhow::Error>((interface, network, changes))
    })
    .await??;
    channel.write_all(&[1]).await?;
    let mut eof = [0];
    loop {
        tokio::select! {
            _ = channel.read(&mut eof) => break,
            change = changes.next() => {
                if change.is_none() || timeout(LIMIT, bus.association(interface.as_str())).await?? != network {
                    break;
                }
            }
        }
    }
    Ok(())
}
