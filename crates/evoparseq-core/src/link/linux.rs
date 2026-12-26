use super::{
    monitor::{unique, Reading},
    netlink, Medium,
};
use std::{
    ffi::CStr,
    fs,
    net::IpAddr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::PathBuf,
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};
use tokio::io::{unix::AsyncFd, Interest};

fn interface(ip: IpAddr) -> Option<(u32, PathBuf)> {
    // SAFETY: getifaddrs owns the linked list until freeifaddrs. Read
    // addresses only through the matching family and copy out the name.
    unsafe {
        let mut head = null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return None;
        }
        let mut path = PathBuf::new();
        let indices =
            std::iter::successors(head.as_ref(), |a| a.ifa_next.as_ref()).filter_map(|a| {
                let addr = a.ifa_addr.as_ref()?;
                let address = match i32::from(addr.sa_family) {
                    libc::AF_INET => IpAddr::from(
                        (*a.ifa_addr.cast::<libc::sockaddr_in>())
                            .sin_addr
                            .s_addr
                            .to_ne_bytes(),
                    ),
                    libc::AF_INET6 => {
                        IpAddr::from((*a.ifa_addr.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr)
                    }
                    _ => return None,
                };
                if address != ip || a.ifa_name.is_null() {
                    return None;
                }
                let name = CStr::from_ptr(a.ifa_name).to_str().ok()?;
                if name.contains('/') || matches!(name, "." | "..") {
                    return None;
                }
                path = PathBuf::from("/sys/class/net").join(name);
                Some(libc::if_nametoindex(a.ifa_name))
            });
        let index = unique(indices);
        libc::freeifaddrs(head);
        Some((index?, path))
    }
}

fn wireless(dir: &std::path::Path) -> bool {
    dir.join("phy80211").exists() || dir.join("wireless").exists()
}

/// Resolve only a unique local Wi-Fi address. Never guess from the default route.
pub fn wifi_interface(ip: IpAddr) -> Option<String> {
    let (index, dir) = interface(ip)?;
    let actual = fs::read_to_string(dir.join("ifindex")).ok()?;
    if index == 0 || actual.trim().parse::<u32>().ok()? != index || !wireless(&dir) {
        return None;
    }
    Some(dir.file_name()?.to_str()?.to_owned())
}

#[test]
fn loopback_is_not_a_wireless_stream() {
    assert_eq!(wifi_interface(std::net::Ipv4Addr::LOCALHOST.into()), None);
}

// A scan can span multiple one-second adapter samples. Refresh the hint
// on existing ACKs only, with a bound if the end event is lost.
// The fast feedback path consumes just the edge, with no clock query.
struct ScanState {
    edge: AtomicBool,
    started: tokio::sync::Notify,
    origin: Instant,
    until_ms: AtomicU64,
}

impl ScanState {
    fn new() -> Self {
        Self {
            edge: AtomicBool::new(false),
            started: tokio::sync::Notify::new(),
            origin: Instant::now(),
            until_ms: AtomicU64::new(0),
        }
    }

    fn update(&self, phase: netlink::Scan, now: Instant) {
        let until = if phase == netlink::Scan::Started {
            // Some measured scans span nearly six seconds. Keep a bound
            // even if the kernel's completion event is lost.
            now.duration_since(self.origin).as_millis() as u64 + 7_000
        } else {
            0
        };
        self.until_ms.store(until, Ordering::Relaxed);
        self.edge.store(true, Ordering::Release);
        if phase == netlink::Scan::Started {
            // Coalesce starts. Wake the existing feedback loop even if the
            // radio goes quiet before the next video packet can arrive.
            self.started.notify_one();
        }
    }

    fn active(&self, now: Instant) -> bool {
        now.duration_since(self.origin).as_millis()
            < u128::from(self.until_ms.load(Ordering::Relaxed))
    }

    fn invalidate(&self) {
        self.until_ms.store(0, Ordering::Relaxed);
        self.edge.store(false, Ordering::Release);
    }
}

struct Listener {
    seen: Arc<ScanState>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn receive(fd: &OwnedFd, bytes: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: receive into bounded storage and verify kernel origin.
    unsafe {
        let mut src: libc::sockaddr_nl = std::mem::zeroed();
        let mut len = size_of_val(&src) as libc::socklen_t;
        let n = libc::recvfrom(
            fd.as_raw_fd(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
            libc::MSG_DONTWAIT | libc::MSG_TRUNC,
            (&raw mut src).cast(),
            &mut len,
        );
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if len as usize != size_of_val(&src) || src.nl_pid != 0 || n as usize > bytes.len() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        Ok(n as usize)
    }
}
impl Listener {
    fn open(index: u32) -> Option<Self> {
        // Only query Generic Netlink family metadata. Never trigger a scan.
        // SAFETY: owned close-on-exec socket, lengths match the typed buffers.
        unsafe {
            let raw = libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_GENERIC,
            );
            if raw < 0 {
                return None;
            }
            let fd = OwnedFd::from_raw_fd(raw);
            let request = netlink::lookup();
            let mut kernel: libc::sockaddr_nl = std::mem::zeroed();
            kernel.nl_family = libc::AF_NETLINK as _;
            if libc::sendto(
                raw,
                request.as_ptr().cast(),
                request.len(),
                0,
                (&raw const kernel).cast(),
                size_of_val(&kernel) as _,
            ) != request.len() as isize
            {
                return None;
            }
            let mut p = libc::pollfd {
                fd: raw,
                events: libc::POLLIN,
                revents: 0,
            };
            if libc::poll(&mut p, 1, 50) != 1 {
                return None;
            }
            let mut bytes = [0; 8192];
            let n = receive(&fd, &mut bytes).ok()?;
            let (family, group) = netlink::scan_group(&bytes[..n])?;
            if libc::setsockopt(
                raw,
                libc::SOL_NETLINK,
                libc::NETLINK_ADD_MEMBERSHIP,
                (&raw const group).cast(),
                size_of_val(&group) as _,
            ) != 0
            {
                return None;
            }
            Self::watch(fd, family, index)
        }
    }

    // Timestamp notifications independently of video/ACK progress. No
    // polling timer, additional thread, or event queue in the media loop.
    fn watch(fd: OwnedFd, family: u16, index: u32) -> Option<Self> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let socket = AsyncFd::with_interest(fd, Interest::READABLE).ok()?;
        let seen = Arc::new(ScanState::new());
        let flag = seen.clone();
        let task = runtime.spawn(async move {
            let mut started: Option<Instant> = None;
            while let Ok(mut ready) = socket.readable().await {
                let result = ready.try_io(|fd| {
                    let mut bytes = [0; 4096];
                    let n = receive(fd.get_ref(), &mut bytes)?;
                    Ok(netlink::event(&bytes[..n], family, index))
                });
                match result {
                    Ok(Ok(Some(phase))) => {
                        let elapsed = Self::record(&flag, &mut started, phase);
                        log::info!(target:crate::diagnostics::TARGET,"wifi_scan phase={phase:?} observed_us={elapsed:?}");
                    }
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                        flag.invalidate();
                        started = None;
                    }
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(Err(_)) => break,
                    _ => {}
                }
            }
            log::warn!(target:crate::diagnostics::TARGET,"wifi_scan listener=stopped");
        });
        Some(Self { seen, task })
    }

    fn record(
        seen: &ScanState,
        started: &mut Option<Instant>,
        phase: netlink::Scan,
    ) -> Option<u128> {
        // Both edges are advisory. A multi-channel scan can last several
        // seconds. Wake feedback at the start without waiting for completion.
        let now = Instant::now();
        seen.update(phase, now);
        if phase == netlink::Scan::Started {
            *started = Some(now);
            return None;
        }
        started.take().map(|t| now.duration_since(t).as_micros())
    }
}

// Keep the event flag accessible while the adapter is on the sampling worker.
// Only Monitor consumes it. Dropping the adapter still stops the listener.
pub(super) struct ScanEvents {
    seen: Arc<ScanState>,
    task: tokio::task::AbortHandle,
}

impl ScanEvents {
    pub fn wake(&self) -> &tokio::sync::Notify {
        &self.seen.started
    }

    pub fn pending_start(&self) -> bool {
        self.seen.edge.load(Ordering::Acquire)
            && !self.task.is_finished()
            && self.seen.active(Instant::now())
    }

    pub fn take(&self) -> bool {
        self.seen.edge.load(Ordering::Relaxed)
            && !self.task.is_finished()
            && self.seen.edge.swap(false, Ordering::Acquire)
    }

    pub fn sample(&self) -> Option<bool> {
        // Sampling the live level must not consume the expedited edge.
        (!self.task.is_finished()).then(|| self.seen.active(Instant::now()))
    }
}

#[derive(Default)]
pub(super) struct Adapter {
    listener: Option<Listener>,
    attempted: Option<u32>,
}
impl Adapter {
    #[cfg(test)]
    pub(super) fn simulated() -> (Self, impl Fn()) {
        let seen = Arc::new(ScanState::new());
        let listener = Listener {
            seen: seen.clone(),
            task: tokio::spawn(std::future::pending()),
        };
        (
            Self {
                listener: Some(listener),
                attempted: Some(3),
            },
            move || seen.update(netlink::Scan::Started, Instant::now()),
        )
    }

    fn needs_listener(&self, index: u32) -> bool {
        self.attempted != Some(index)
            || self.listener.as_ref().is_some_and(|l| l.task.is_finished())
    }
    pub fn scan_events(&self) -> Option<ScanEvents> {
        self.listener.as_ref().map(|listener| ScanEvents {
            seen: listener.seen.clone(),
            task: listener.task.abort_handle(),
        })
    }

    pub fn read(&mut self, ip: IpAddr) -> Option<Reading> {
        let (index, dir) = interface(ip)?;
        let value = |name: &str| {
            fs::read_to_string(dir.join(name))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        };
        let medium = if wireless(&dir) {
            Medium::Wifi
        } else if value("type") == Some(1) && dir.join("device").exists() {
            Medium::Wired
        } else {
            Medium::Other
        };
        if medium != Medium::Wifi {
            self.listener = None;
            self.attempted = None;
        } else if self.needs_listener(index) {
            self.listener = Listener::open(index);
            self.attempted = Some(index);
        }
        let drops = value("statistics/rx_dropped").zip(value("statistics/tx_dropped"));
        (value("ifindex") == Some(u64::from(index))).then_some(Reading {
            index,
            medium,
            drops,
            scanning: None, // read on the feedback path, after the worker returns
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scan_progress_spans_periodic_samples_and_expires_without_an_end_event() {
        use netlink::Scan::*;
        let s = ScanState::new();
        let at = |ms| s.origin + std::time::Duration::from_millis(ms);
        assert!(!s.active(at(0)));
        s.update(Started, at(100));
        assert!(s.active(at(100)));
        assert!(s.active(at(3_278)));
        assert!(s.active(at(6_100)));
        assert!(!s.active(at(7_100)));
        for end in [Aborted, Completed] {
            s.update(Started, at(5_000));
            s.update(end, at(5_002));
            assert!(!s.active(at(5_003)));
        }
        s.update(Started, at(9_000));
        s.invalidate();
        assert!(!s.active(at(9_001)));
        assert!(!s.edge.load(Ordering::Relaxed));
    }

    #[test]
    fn no_runtime_leaves_scan_monitoring_optional() {
        let (reader, _writer) = std::os::unix::net::UnixDatagram::pair().unwrap();
        assert!(Listener::watch(reader.into(), 44, 3).is_none());
    }
    #[tokio::test]
    async fn passive_scan_watcher_is_bound_to_the_adapter_lifetime() {
        let (reader, _writer) = std::os::unix::net::UnixDatagram::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let temporary = Listener::watch(reader.try_clone().unwrap().into(), 44, 3).unwrap();
        let stopped = temporary.task.abort_handle();
        drop(temporary);
        let listener = Listener::watch(reader.into(), 44, 3).unwrap();
        let handle = listener.task.abort_handle();
        let adapter = Adapter {
            listener: Some(listener),
            attempted: Some(3),
        };
        let events = adapter.scan_events().unwrap();
        assert!(!events.take());
        assert_eq!(events.sample(), Some(false));
        assert!(!adapter.needs_listener(3));
        let flag = &adapter.listener.as_ref().unwrap().seen;
        let mut start = None;
        let announced = events.wake().notified();
        Listener::record(flag, &mut start, netlink::Scan::Started);
        tokio::time::timeout(std::time::Duration::from_secs(1), announced)
            .await
            .unwrap();
        assert!(events.pending_start());
        assert_eq!(events.sample(), Some(true));
        assert!(events.pending_start());
        assert!(events.take());
        assert!(!events.pending_start());
        assert!(!events.take());
        assert_eq!(events.sample(), Some(true));
        assert!(Listener::record(flag, &mut start, netlink::Scan::Completed).is_some());
        assert!(!events.pending_start());
        assert!(events.take());
        assert!(!events.take());
        assert_eq!(events.sample(), Some(false));
        assert!(Listener::record(flag, &mut start, netlink::Scan::Aborted).is_none());
        handle.abort();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !handle.is_finished() || !stopped.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(adapter.needs_listener(3));
        assert_eq!(events.sample(), None);
        assert!(!events.take());
    }
}
