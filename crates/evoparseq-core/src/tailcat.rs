//! Optional connected UDP carrier. Only authenticated EvoParseq signaling may
//! start a listener. No forwarding, persistent keys or Tailcat CLI.
#[cfg(any(test, all(windows, feature = "host-capture")))]
#[path = "tailcat_child.rs"]
pub(crate) mod child;
#[path = "tailcat_path.rs"]
pub(crate) mod path;
use anyhow::{ensure, Context, Result};
#[cfg(all(windows, feature = "host-capture", not(test)))]
pub(super) use child::Pending as HostListener;
use serde_json::Value;
use std::{
    ffi::{c_char, c_void, CStr, CString},
    net::SocketAddr,
    ptr::null_mut,
    sync::{Arc, OnceLock},
    time::Instant,
};
use tokio::sync::{mpsc, Mutex};
use webrtc_util::{Error, Result as Io};
#[cfg(test)]
pub(super) use Listener as HostListener;
type ErrOut = *mut *mut c_char;
type New = unsafe extern "C" fn(*mut c_char, *mut u64, ErrOut) -> i32;
type Open = unsafe extern "C" fn(u64, u64, u16, i32, *mut u64, ErrOut) -> i32;
type ParseAddress = unsafe extern "C" fn(*mut c_char, *mut *mut c_char, ErrOut) -> i32;
type RelayPing = unsafe extern "C" fn(u64, u64, *mut i32, ErrOut) -> i32;
type Info = unsafe extern "C" fn(u64, u64, *mut *mut c_char, ErrOut) -> i32;
type Transfer = unsafe extern "C" fn(u64, u64, *mut c_void, usize, *mut usize, ErrOut) -> i32;
const UDP: i32 = 2;
const PORT: u16 = 4433;
const MTU: usize = 1232;
const TIMEOUT: i32 = 3;
pub(super) const LIMITED_BPS: u32 = 10_000_000;
#[cfg(any(feature = "host-capture", test))]
pub(super) const VIDEO_CAP: u32 = LIMITED_BPS * 7 / 10;

#[cfg_attr(test, derive(Clone, Copy))]
struct Api {
    token: unsafe extern "C" fn(i64, *mut u64, ErrOut) -> i32,
    close: unsafe extern "C" fn(u64, ErrOut) -> i32,
    free: unsafe extern "C" fn(*mut c_void),
    client: New,
    #[cfg(any(feature = "host-capture", test))]
    server: New,
    #[cfg(any(feature = "host-capture", test))]
    listen: Open,
    dial: Open,
    #[cfg(any(feature = "host-capture", test))]
    accept: unsafe extern "C" fn(u64, u64, *mut u64, ErrOut) -> i32,
    #[cfg(any(feature = "host-capture", test))]
    info: Info,
    parse_address: Option<ParseAddress>,
    probe: Info,
    relay_ping: Option<RelayPing>,
    read: Transfer,
    write: Transfer,
}
static API: OnceLock<Option<Api>> = OnceLock::new();
fn load() -> Result<&'static Api> {
    API.get_or_init(|| load_library().ok())
        .as_ref()
        .context("Tailcat unavailable. Install the complete EvoParseq package.")
}
#[cfg(windows)]
static IMAGE: OnceLock<&'static [u8]> = OnceLock::new();
#[cfg(windows)]
pub fn register_tailcat_image(image: &'static [u8]) {
    let _ = IMAGE.set(image);
}

#[cfg(windows)]
fn client_image(image: &[u8]) -> Result<(std::path::PathBuf, std::fs::File)> {
    let root = std::path::PathBuf::from(
        std::env::var_os("LOCALAPPDATA").context("missing local app data")?,
    )
    .join("EvoParseq")
    .join("runtime");
    verify_image(&root, image)
}
#[cfg(windows)]
fn verify_image(
    root: &std::path::Path,
    image: &[u8],
) -> Result<(std::path::PathBuf, std::fs::File)> {
    use sha2::{Digest, Sha256};
    use std::{
        fs::OpenOptions,
        io::{Read, Write},
        os::windows::fs::OpenOptionsExt,
    };
    ensure!(root.is_absolute(), "invalid application location");
    std::fs::create_dir_all(root)?;
    let path = root.join(format!("tailcat-{:x}.dll", Sha256::digest(image)));
    if !path.try_exists()? {
        let temp = root.join(format!("tailcat-{}.tmp", crate::signaling::session_id()?));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        let result = file.write_all(image);
        drop(file);
        let installed = result.and_then(|_| std::fs::hard_link(&temp, &path));
        let _ = std::fs::remove_file(temp);
        if let Err(e) = installed {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e.into());
            }
        }
    }
    // Hold a read-only sharing lock through LoadLibrary. Never load a substituted DLL.
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(0x00200000)
        .open(&path)?;
    ensure!(
        file.metadata()?.len() == image.len() as u64,
        "unexpected Tailcat DLL size"
    );
    let mut buf = [0; 16384];
    for chunk in image.chunks(buf.len()) {
        file.read_exact(&mut buf[..chunk.len()])?;
        ensure!(
            chunk == &buf[..chunk.len()],
            "Tailcat DLL integrity check failed"
        );
    }
    Ok((path, file))
}
fn load_library() -> Result<Api> {
    let file = std::env::current_exe()?.with_file_name(if cfg!(windows) {
        "libtailcat.dll"
    } else {
        "libtailcat.so"
    });
    #[cfg(windows)]
    let embedded = IMAGE.get().map(|bytes| client_image(bytes)).transpose()?;
    #[cfg(windows)]
    let file = embedded.as_ref().map_or(file, |(path, _)| path.clone());
    // SAFETY: absolute application-local path only. The official Go runtime
    // must never be unloaded, even after an ABI mismatch. ABI v1 tailcat.h.
    unsafe {
        let lib = std::mem::ManuallyDrop::new(libloading::Library::new(file)?);
        let version: unsafe extern "C" fn() -> u32 = *lib.get(b"tc_abi_version")?;
        ensure!(version() == 1, "unsupported Tailcat ABI");
        Ok(Api {
            token: *lib.get(b"tc_token_new")?,
            close: *lib.get(b"tc_close")?,
            free: *lib.get(b"tc_free")?,
            client: *lib.get(b"tc_client_new")?,
            #[cfg(any(feature = "host-capture", test))]
            server: *lib.get(b"tc_server_new")?,
            #[cfg(any(feature = "host-capture", test))]
            listen: *lib.get(b"tc_server_listen")?,
            dial: *lib.get(b"tc_client_dial")?,
            #[cfg(any(feature = "host-capture", test))]
            accept: *lib.get(b"tc_listener_accept")?,
            #[cfg(any(feature = "host-capture", test))]
            info: *lib.get(b"tc_info")?,
            parse_address: lib
                .get::<ParseAddress>(b"tc_address_parse")
                .ok()
                .map(|symbol| *symbol),
            probe: *lib.get(b"tc_client_disco_ping")?,
            relay_ping: lib
                .get::<RelayPing>(b"tc_client_ping")
                .ok()
                .map(|symbol| *symbol),
            read: *lib.get(b"tc_conn_read")?,
            write: *lib.get(b"tc_conn_write")?,
        })
    }
}
struct Handle(&'static Api, u64);
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: unique nonzero handle, error text deliberately discarded.
        unsafe {
            (self.0.close)(self.1, null_mut());
        }
    }
}
impl Api {
    fn create(&'static self, call: impl FnOnce(*mut u64) -> i32) -> Result<Handle> {
        let mut id = 0;
        let status = call(&mut id);
        let handle = (id != 0).then(|| Handle(self, id));
        ensure!(status == 0, "Tailcat operation failed ({status})");
        handle.context("Tailcat returned no handle")
    }
    fn deadline(&'static self, ms: i64) -> Result<Handle> {
        // SAFETY: synchronous ABI, output valid for the call.
        self.create(|out| unsafe { (self.token)(ms * 1_000_000, out, null_mut()) })
    }
    fn peer(&'static self, make: New, config: &str) -> Result<Handle> {
        let config = CString::new(config)?;
        // SAFETY: libtailcat borrows the NUL-terminated input for this call.
        self.create(|out| unsafe { make(config.as_ptr().cast_mut(), out, null_mut()) })
    }
}
impl Handle {
    #[cfg(any(feature = "host-capture", test))]
    fn json(&self, call: Info, deadline: &Handle) -> Result<Value> {
        self.query_json(call, deadline).map_err(anyhow::Error::msg)
    }
    fn query_json(&self, call: Info, deadline: &Handle) -> Result<Value, &'static str> {
        let mut out = null_mut();
        // SAFETY: caller owns returned string and releases it in the same runtime.
        unsafe {
            let status = call(self.1, deadline.1, &mut out, null_mut());
            let value = if out.is_null() {
                Err("empty_response")
            } else {
                let value = serde_json::from_slice(CStr::from_ptr(out).to_bytes());
                (self.0.free)(out.cast());
                value.map_err(|_| "invalid_json")
            };
            match status {
                0 => value,
                TIMEOUT => Err("timeout"),
                4 => Err("cancelled"),
                _ => Err("query_failed"),
            }
        }
    }
    fn open(&self, call: Open) -> Result<Handle> {
        let deadline = self.0.deadline(8000)?;
        // SAFETY: parent and token stay live through synchronous UDP startup.
        self.0
            .create(|out| unsafe { call(self.1, deadline.1, PORT, UDP, out, null_mut()) })
    }
}
#[cfg(any(feature = "host-capture", test))]
pub(super) struct Listener {
    listener: Handle,
    server: Handle,
}
#[cfg(any(feature = "host-capture", test))]
impl Listener {
    #[cfg(test)]
    pub async fn start() -> Result<(Self, String)> {
        tokio::task::spawn_blocking(|| Self::bind(load()?)).await?
    }
    fn bind(api: &'static Api) -> Result<(Self, String)> {
        let server = api.peer(api.server, "{}")?;
        let listener = server.open(api.listen)?;
        let info = server.json(api.info, &api.deadline(1000)?)?;
        let address = info["address"]
            .as_str()
            .context("missing Tailcat address")?
            .to_owned();
        Ok((Self { listener, server }, address))
    }
    #[cfg(test)]
    pub async fn accept(self) -> Result<Arc<Socket>> {
        let flow = tokio::task::spawn_blocking(move || self.accept_one()).await??;
        Socket::start(flow, true)
    }
    fn accept_one(self) -> Result<Flow> {
        let api = self.server.0;
        let token = api.deadline(8000)?;
        // SAFETY: listener outlives accept. Accepted flows belong to the server.
        let conn =
            api.create(|out| unsafe { (api.accept)(self.listener.1, token.1, out, null_mut()) })?;
        Ok(Flow {
            conn,
            _owner: self.server,
        })
    }
}
struct Flow {
    conn: Handle,
    _owner: Handle,
}
fn probe_route(probe: &Value) -> &'static str {
    if probe["endpoint"].as_str().is_some_and(|s| !s.is_empty()) {
        "direct"
    } else if probe["derp_region_id"].as_u64().is_some_and(|id| id > 0) {
        "derp"
    } else {
        "unknown"
    }
}
// Resolve only public node identities. Neither the address nor returned keys
// cross into the desktop or logs. A missing optional symbol disables naming only.
fn relay_nodes(api: &Api, address: &str) -> Option<crate::control::RelayNodes> {
    let parse = api.parse_address?;
    let text = CString::new(address).ok()?;
    let mut out = null_mut();
    // SAFETY: ABI v1 borrows the NUL-terminated input for this call and
    // returns independently allocated metadata released by the same library.
    let metadata: Value = unsafe {
        let rc = parse(text.as_ptr().cast_mut(), &mut out, null_mut());
        if out.is_null() {
            return None;
        }
        let result = serde_json::from_slice(CStr::from_ptr(out).to_bytes());
        (api.free)(out.cast());
        if rc != 0 {
            return None;
        }
        result.ok()?
    };
    let mut nodes = crate::control::RelayNodes::new();
    for region in metadata["regions"].as_array()? {
        let id = region["RegionID"].as_u64()?;
        let mut names = Vec::new();
        for node in region["Nodes"].as_array()? {
            let name = node["HostName"].as_str()?;
            if name.is_empty() || name.len() > 253 {
                return None;
            }
            names.push(name.to_owned());
        }
        if names.is_empty() || id == 0 || nodes.insert(id, names).is_some() {
            return None;
        }
    }
    (!nodes.is_empty()).then_some(nodes)
}
pub(super) fn discover_nodes(directory: &Arc<crate::control::RelayDirectory>, address: String) {
    let weak = Arc::downgrade(directory);
    tokio::task::spawn_blocking(move || {
        let Some(nodes) = load().ok().and_then(|api| relay_nodes(api, &address)) else {
            return;
        };
        if let Some(directory) = weak.upgrade() {
            let _ = directory.nodes.set(nodes);
        }
    });
}
fn connect(api: &'static Api, address: &str) -> Result<Flow> {
    let client = api.peer(
        api.client,
        &serde_json::json!({"address":address}).to_string(),
    )?;
    let conn = client.open(api.dial)?;
    Ok(Flow {
        conn,
        _owner: client,
    })
}
pub(super) async fn dial(address: String) -> Result<Arc<Socket>> {
    Socket::start(
        tokio::task::spawn_blocking(move || connect(load()?, &address)).await??,
        false,
    )
}

// Count encrypted DTLS bytes, including repairs, audio and controls. Retain
// the partial oldest 10 ms bucket so no sliding second exceeds 625000 bytes.
struct Budget {
    epoch: Instant,
    tick: u64,
    buckets: [usize; 101],
    total: usize,
    limit: usize,
}
impl Budget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            epoch: Instant::now(),
            tick: 0,
            buckets: [0; 101],
            total: 0,
        }
    }
    fn charge(&mut self, bytes: usize) -> bool {
        self.admit(self.epoch.elapsed().as_millis() as u64 / 10, bytes)
    }
    fn admit(&mut self, tick: u64, bytes: usize) -> bool {
        while self.tick < tick {
            self.tick = self.tick.max(tick.saturating_sub(101)) + 1;
            self.total -= std::mem::take(&mut self.buckets[(self.tick % 101) as usize]);
        }
        if bytes > self.limit - self.total {
            return false;
        }
        self.buckets[(tick % 101) as usize] += bytes;
        self.total += bytes;
        true
    }
}
struct Datagram {
    // Leave room for the anonymous pipe length prefix in the same datagram.
    bytes: [u8; MTU + 2],
    size: usize,
}
impl Datagram {
    fn payload(&self) -> &[u8] {
        &self.bytes[2..2 + self.size]
    }
}

// One writer per flow. Reuse only the first 2 ms of a 10 ms deadline;
// never wait to form a batch or replay a possibly transmitted datagram.
#[derive(Default)]
struct WriteDeadline(Option<(Instant, Handle)>);
impl WriteDeadline {
    fn token(&mut self, api: &'static Api, now: Instant) -> Result<u64> {
        if let Some((start, token)) = &self.0 {
            if now.duration_since(*start) < std::time::Duration::from_millis(2) {
                return Ok(token.1);
            }
        }
        let token = api.deadline(10)?;
        let id = token.1;
        self.0 = Some((now, token));
        Ok(id)
    }
}
impl Flow {
    fn read_loop(&self, tx: mpsc::Sender<Datagram>) -> Result<()> {
        self.pump(
            || !tx.is_closed(),
            |packet| {
                tx.blocking_send(packet)
                    .map_err(|_| anyhow::anyhow!("Tailcat receiver closed"))
            },
        )
    }
    fn pump(
        &self,
        open: impl Fn() -> bool,
        mut deliver: impl FnMut(Datagram) -> Result<()>,
    ) -> Result<()> {
        let api = self.conn.0;
        while open() {
            let token = api.deadline(250)?;
            loop {
                let mut packet = Datagram {
                    bytes: [0; MTU + 2],
                    size: 0,
                };
                // SAFETY: this is the only reader. Storage remains owned until return.
                let status = unsafe {
                    (api.read)(
                        self.conn.1,
                        token.1,
                        packet.bytes[2..].as_mut_ptr().cast(),
                        MTU,
                        &mut packet.size,
                        null_mut(),
                    )
                };
                ensure!(packet.size <= MTU, "invalid UDP length");
                if packet.size > 0 {
                    deliver(packet)?;
                }
                if status == TIMEOUT {
                    break;
                }
                ensure!(status == 0, "Tailcat read failed");
            }
        }
        Ok(())
    }
    fn send(&self, data: &[u8], deadline: &mut WriteDeadline) -> Result<()> {
        let api = self.conn.0;
        let token = deadline.token(api, Instant::now())?;
        let mut count = 0;
        // SAFETY: tc_conn_write borrows input until return. No partial replay.
        let status = unsafe {
            (api.write)(
                self.conn.1,
                token,
                data.as_ptr().cast_mut().cast(),
                data.len(),
                &mut count,
                null_mut(),
            )
        };
        if status != 0 {
            deadline.0 = None;
        }
        ensure!(
            status == TIMEOUT || (status == 0 && count == data.len()),
            "Tailcat UDP send failed"
        );
        Ok(())
    }
}
struct Write {
    packet: Datagram,
    done: tokio::sync::oneshot::Sender<Io<usize>>,
}
fn allowance(host: bool) -> usize {
    // Reserve 500 kbps for input, feedback and client control traffic.
    const CLIENT_BYTES: usize = 500_000 / 8;
    if host {
        LIMITED_BPS as usize / 8 - CLIENT_BYTES
    } else {
        CLIENT_BYTES
    }
}
pub(super) struct Socket {
    writer: std::sync::Mutex<Option<mpsc::Sender<Write>>>,
    rx: Mutex<mpsc::Receiver<Datagram>>,
    #[cfg(all(windows, any(feature = "host-capture", test)))]
    child: std::sync::Mutex<Option<child::Guard>>,
    lease: Arc<path::Lease>,
    probe: Option<Arc<Flow>>,

    closed: tokio::sync::watch::Sender<bool>,
}
fn closed() -> Error {
    Error::Other("Tailcat UDP flow closed".into())
}
impl Socket {
    fn start(flow: Flow, host: bool) -> Result<Arc<Self>> {
        let flow = Arc::new(flow);
        let mut deadline = WriteDeadline::default();
        let reader = flow.clone();
        let probe = (!host).then(|| flow.clone());
        Self::workers(
            host,
            probe,
            move |tx| reader.read_loop(tx),
            move |packet| flow.send(packet.payload(), &mut deadline),
        )
    }
    fn workers(
        host: bool,
        probe: Option<Arc<Flow>>,
        receive: impl FnOnce(mpsc::Sender<Datagram>) -> Result<()> + Send + 'static,
        mut send: impl FnMut(&mut Datagram) -> Result<()> + Send + 'static,
    ) -> Result<Arc<Self>> {
        let lease = Arc::new(path::Lease::default());
        let meter = lease.clone();
        let (tx, rx) = mpsc::channel(1);
        // Synchronous ABI has no pollable descriptor. One packet hands off
        // directly to the existing DTLS reader, never a frame or jitter queue.
        std::thread::Builder::new()
            .name("tailcat-rx".into())
            .spawn(move || {
                let _ = receive(tx);
            })?;
        // One synchronous writer owns the rolling meter. Await each completion
        // before DTLS submits the next datagram. No per-packet task spawning.
        let (writer, mut jobs) = mpsc::channel::<Write>(1);
        let (closed_tx, closed_rx) = tokio::sync::watch::channel(false);
        std::thread::Builder::new().name("tailcat-tx".into()).spawn(move||{
            let mut budget=Budget::new(allowance(host));
            let mut dropped=0u64;
            while let Some(Write{mut packet,done})=jobs.blocking_recv(){
                if *closed_rx.borrow(){break;}
                if done.is_closed(){continue;}
                let result=if meter.direct() || budget.charge(packet.size){
                    send(&mut packet).map(|()|packet.size).map_err(|_|closed())
                }else{
                    // Model an outbound UDP drop instead of delaying live video.
                    dropped=dropped.saturating_add(1);
                    if dropped.is_power_of_two(){log::warn!(target:crate::diagnostics::TARGET,"tailcat_rate_drops={dropped}");}
                    Ok(packet.size)
                };
                let _=done.send(result);
            }
        })?;
        Ok(Arc::new(Self {
            writer: std::sync::Mutex::new(Some(writer)),
            rx: Mutex::new(rx),
            #[cfg(all(windows, any(feature = "host-capture", test)))]
            child: std::sync::Mutex::new(None),
            closed: closed_tx,
            lease,
            probe,
        }))
    }
}
#[async_trait::async_trait]
impl webrtc_util::Conn for Socket {
    async fn connect(&self, _: SocketAddr) -> Io<()> {
        Err(Error::Other("connected Tailcat flow".into()))
    }
    async fn recv(&self, buf: &mut [u8]) -> Io<usize> {
        let mut close = self.closed.subscribe();
        if *close.borrow() {
            return Err(closed());
        }
        let mut rx = self.rx.lock().await;
        let packet = tokio::select! { _=close.changed()=>return Err(closed()),packet=rx.recv()=>packet.ok_or_else(closed)?};
        let target = buf.get_mut(..packet.size).ok_or_else(closed)?;
        target.copy_from_slice(packet.payload());
        Ok(packet.size)
    }
    async fn recv_from(&self, _: &mut [u8]) -> Io<(usize, SocketAddr)> {
        Err(closed())
    }
    async fn send(&self, buf: &[u8]) -> Io<usize> {
        if *self.closed.borrow() {
            return Err(closed());
        }
        if buf.len() > MTU {
            return Err(Error::Other("oversized Tailcat UDP datagram".into()));
        }
        let writer = self
            .writer
            .lock()
            .map_err(|_| closed())?
            .clone()
            .ok_or_else(closed)?;
        let slot = match writer.try_reserve_owned() {
            Ok(slot) => slot,
            Err(mpsc::error::TrySendError::Full(_)) => return Ok(buf.len()),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(closed()),
        };
        let (done, result) = tokio::sync::oneshot::channel();
        let mut packet = Datagram {
            bytes: [0; MTU + 2],
            size: buf.len(),
        };
        packet.bytes[2..2 + buf.len()].copy_from_slice(buf);
        drop(slot.send(Write { packet, done }));
        // A timeout may already have transmitted bytes. Never replay a stale datagram.
        match tokio::time::timeout(std::time::Duration::from_millis(10), result).await {
            Ok(completion) => completion.map_err(|_| closed())?,
            Err(_) => Ok(buf.len()),
        }
    }
    async fn send_to(&self, _: &[u8], _: SocketAddr) -> Io<usize> {
        Err(closed())
    }
    fn local_addr(&self) -> Io<SocketAddr> {
        Err(Error::Other("Tailcat has no local OS socket".into()))
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }
    async fn close(&self) -> Io<()> {
        self.closed.send_replace(true);
        drop(self.writer.lock().map_err(|_| closed())?.take());
        self.rx.lock().await.close();
        #[cfg(all(windows, any(feature = "host-capture", test)))]
        drop(self.child.lock().map_err(|_| closed())?.take());
        Ok(())
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        route::Attempt,
        secure::{Identity, Peer},
        signaling::{session_id, unix_seconds, Body, Protection, Signal},
        transport::Endpoint,
    };
    use std::{collections::VecDeque, sync::Mutex as StdMutex, time::Duration};
    use webrtc_util::Conn;
    #[test]
    fn writer_reuses_only_fresh_tokens() -> Result<()> {
        let start = Instant::now();
        let mut deadline = WriteDeadline::default();
        assert_eq!(deadline.token(&MOCK, start)?, 7);
        deadline.token(&MOCK, start + Duration::from_micros(1999))?;
        assert_eq!(deadline.0.as_ref().unwrap().0, start);
        let next = start + Duration::from_millis(2);
        deadline.token(&MOCK, next)?;
        assert_eq!(deadline.0.as_ref().unwrap().0, next);
        unsafe extern "C" fn timeout(
            _: u64,
            _: u64,
            _: *mut c_void,
            _: usize,
            _: *mut usize,
            _: ErrOut,
        ) -> i32 {
            TIMEOUT
        }
        static EXPIRED: Api = Api {
            write: timeout,
            ..MOCK
        };
        let flow = Flow {
            conn: Handle(&EXPIRED, 3),
            _owner: Handle(&EXPIRED, 2),
        };
        let mut expired = WriteDeadline::default();
        flow.send(b"dtls", &mut expired)?;
        assert!(expired.0.is_none());
        Ok(())
    }
    #[test]
    fn encrypted_bytes_stay_below_cap_across_second_boundaries() {
        assert_eq!(VIDEO_CAP, 7_000_000);
        assert_eq!(allowance(false), 62_500);
        assert_eq!(allowance(true) + allowance(false), 1_250_000);
        let mut budget = Budget::new(1_250_000);
        assert!(budget.admit(99, 1_250_000));
        assert!(!budget.admit(100, 1));
        assert!(!budget.admit(199, 1));
        assert!(budget.admit(200, 1_250_000));
        assert!(budget.admit(10000, 500_000));
        assert!(!budget.admit(10000, 750_001));
        let mut recent = VecDeque::new();
        let mut sum = 0;
        for ms in 101010..105500 {
            while recent.front().is_some_and(|&(sent, _)| sent + 1000 <= ms) {
                sum -= recent.pop_front().unwrap().1;
            }
            let bytes = 1_000 + ms as usize % 200;
            for _ in 0..2 {
                if budget.admit(ms / 10, bytes) {
                    recent.push_back((ms, bytes));
                    sum += bytes;
                }
                assert!(sum <= 1_250_000);
            }
        }
        assert!(sum > 1_200_000);
    }
    // Two in-process datagram endpoints behind the same ABI as the Go library.
    // Exercises actual pinned DTLS without network access or production secrets.
    static QUEUES: [StdMutex<VecDeque<Vec<u8>>>; 4] = [const { StdMutex::new(VecDeque::new()) }; 4];
    unsafe extern "C" fn token(ns: i64, out: *mut u64, _: ErrOut) -> i32 {
        if ns <= 0 {
            return TIMEOUT;
        }
        unsafe { *out = 7 };
        0
    }
    unsafe extern "C" fn peer(input: *mut c_char, out: *mut u64, _: ErrOut) -> i32 {
        let config = unsafe { CStr::from_ptr(input) }.to_bytes();
        unsafe {
            *out = match config {
                b"{}" => 1,
                br#"{"address":"fixture"}"# => 2,
                _ => return 1,
            }
        };
        0
    }
    unsafe extern "C" fn open(
        id: u64,
        token: u64,
        port: u16,
        network: i32,
        out: *mut u64,
        _: ErrOut,
    ) -> i32 {
        if (token, port, network) != (7, PORT, UDP) {
            return 1;
        }
        unsafe {
            *out = match id {
                1 => 8,
                2 => 3,
                _ => return 1,
            }
        };
        0
    }
    unsafe extern "C" fn accept(listener: u64, token: u64, out: *mut u64, _: ErrOut) -> i32 {
        if (listener, token) != (8, 7) {
            return 1;
        }
        unsafe { *out = 4 };
        0
    }
    unsafe extern "C" fn info(id: u64, _: u64, out: *mut *mut c_char, _: ErrOut) -> i32 {
        let text = match id {
            1 => c"{\"address\":\"fixture\"}",
            2 => c"{\"endpoint\":\"\"}",
            8 => return TIMEOUT,
            9 => return 4,
            10 => c"bad json",
            11 => return 0,
            _ => return 1,
        };
        unsafe { *out = text.to_owned().into_raw() };
        0
    }
    unsafe extern "C" fn free(ptr: *mut c_void) {
        drop(unsafe { CString::from_raw(ptr.cast()) });
    }
    unsafe extern "C" fn close(_: u64, _: ErrOut) -> i32 {
        0
    }
    unsafe extern "C" fn read<const BASE: usize>(
        id: u64,
        _: u64,
        buf: *mut c_void,
        n: usize,
        count: *mut usize,
        _: ErrOut,
    ) -> i32 {
        let Some(queue) = QUEUES.get(BASE + (id % 2) as usize) else {
            return 1;
        };
        let packet = queue.lock().unwrap().pop_front();
        if let Some(packet) = packet {
            if packet.len() > n {
                return 1;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(packet.as_ptr(), buf.cast(), packet.len());
                *count = packet.len();
            }
            0
        } else {
            std::thread::sleep(Duration::from_millis(1));
            TIMEOUT
        }
    }
    unsafe extern "C" fn write<const BASE: usize>(
        id: u64,
        _: u64,
        buf: *mut c_void,
        n: usize,
        count: *mut usize,
        _: ErrOut,
    ) -> i32 {
        let bytes = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), n) };
        QUEUES[BASE + 1 - (id % 2) as usize]
            .lock()
            .unwrap()
            .push_back(bytes.to_vec());
        unsafe { *count = n };
        0
    }
    pub(super) static MOCK: Api = Api {
        token,
        close,
        free,
        client: peer,
        server: peer,
        listen: open,
        dial: open,
        accept,
        info,
        parse_address: None,
        probe: info,
        relay_ping: None,
        read: read::<0>,
        write: write::<0>,
    };
    #[cfg(windows)]
    pub(crate) fn install_session_fixture() {
        assert!(API
            .set(Some(Api {
                read: read::<2>,
                write: write::<2>,
                ..MOCK
            }))
            .is_ok());
    }
    #[test]
    fn address_metadata_is_local_and_names_require_unambiguous_ids() {
        unsafe extern "C" fn parse(input: *mut c_char, out: *mut *mut c_char, _: ErrOut) -> i32 {
            // SAFETY: test fixture follows the same borrowed input and owned output ABI.
            unsafe {
                *out = CStr::from_ptr(input).to_owned().into_raw();
            }
            0
        }
        let api = Api {
            parse_address: Some(parse),
            ..MOCK
        };
        assert!(relay_nodes(&MOCK, "{}").is_none());
        assert!(relay_nodes(&api, "invalid").is_none());
        assert!(relay_nodes(&api, r#"{"regions":[]}"#).is_none());
        let r = r#"{"RegionID":1,"Nodes":[{"HostName":"tc303a.ipn.dev"}]}"#;
        let nodes = relay_nodes(&api, &format!(r#"{{"regions":[{r}]}}"#)).unwrap();
        assert_eq!(nodes[&1], ["tc303a.ipn.dev"]);
        assert!(relay_nodes(&api, &format!(r#"{{"regions":[{r},{r}]}}"#)).is_none());
        assert!(relay_nodes(&api, r#"{"regions":[{"RegionID":1,"Nodes":[]}]}"#).is_none());
    }
    #[test]
    fn discovery_reports_only_observed_probe_paths() {
        use serde_json::json;
        assert_eq!(
            probe_route(&json!({"endpoint":"test","derp_region_id":1})),
            "direct"
        );
        assert_eq!(
            probe_route(&json!({"endpoint":"","derp_region_id":1})),
            "derp"
        );
        assert_eq!(probe_route(&json!({"derp_region_id":0})), "unknown");
        assert_eq!(probe_route(&Value::Null), "unknown");
    }
    #[test]
    #[cfg(windows)]
    fn embedded_image_requires_exact_immutable_bytes() -> Result<()> {
        let dir = std::env::temp_dir().join(crate::signaling::session_id()?);
        let sample = vec![42; 17123];
        let (file, guard) = verify_image(&dir, &sample)?;
        assert!(std::fs::write(&file, b"denied").is_err());
        drop(guard);
        assert!(verify_image(&dir, &sample).is_ok());
        std::fs::write(&file, vec![43; sample.len()])?;
        assert!(verify_image(&dir, &sample).is_err());
        std::fs::write(&file, b"short")?;
        assert!(verify_image(&dir, &sample).is_err());
        std::fs::remove_file(file)?;
        std::fs::remove_dir(dir)?;
        Ok(())
    }
    #[test]
    fn invalid_handles_and_queries_fail_closed() {
        assert!(MOCK.create(|_| 0).is_err());
        assert!(MOCK.deadline(0).is_err());
        assert!(MOCK.peer(peer, "abc\0def").is_err());
        assert!(connect(&MOCK, "wrong").is_err());
        let token = MOCK.deadline(10).unwrap();
        assert!(token.json(info, &token).is_err());
        for (id, reason) in [
            (8, "timeout"),
            (9, "cancelled"),
            (10, "invalid_json"),
            (11, "empty_response"),
        ] {
            assert_eq!(Handle(&MOCK, id).query_json(info, &token), Err(reason));
        }
        assert!(token.open(open).is_err());
    }
    #[tokio::test]
    async fn paired_udp_round_trip() -> Result<()> {
        let mut client = Endpoint::new(Attempt::Direct, None, true).await?;
        let mut server = Endpoint::new(Attempt::Direct, None, true).await?;
        assert!(client.tailcat_description(String::new()).is_err());
        let a = Identity::generate();
        let b = Identity::generate();
        let ap = Peer::parse(&a.public.to_string())?;
        client.secure(Some(&Arc::new(Protection {
            identity: a.into(),
            peer: b.public.clone(),
        })))?;
        server.secure(Some(&Arc::new(Protection {
            identity: b.into(),
            peer: ap,
        })))?;
        let (listener, address) = Listener::bind(&MOCK)?;
        let offer = server.tailcat_description(address.clone())?;
        let answer = client.tailcat_description(String::new())?;
        let id = session_id()?;
        let valid = |body| Signal::new(id.clone(), body)?.validate(unix_seconds()?);
        valid(Body::Offer {
            description: offer.clone(),
        })?;
        valid(Body::Answer {
            description: answer.clone(),
        })?;
        assert!(valid(Body::Offer {
            description: answer.clone()
        })
        .is_err());
        assert!(valid(Body::Answer {
            description: offer.clone()
        })
        .is_err());
        assert!(server.tailcat_description("a".repeat(4097)).is_err());
        assert!(server.tailcat_description("bad address".into()).is_err());
        let mut mixed = offer.clone();
        mixed.candidates.push("unexpected".into());
        assert!(mixed.validate().is_err());
        let tx = Socket::start(connect(&MOCK, &address)?, false)?;
        let rx = listener.accept().await?;
        let addr = "127.0.0.1:1234".parse()?;
        assert!(tx.connect(addr).await.is_err());
        assert!(tx.send_to(b"data", addr).await.is_err());
        assert!(tx.recv_from(&mut [0; 16]).await.is_err());
        assert!(tx.local_addr().is_err());
        assert!(tx.remote_addr().is_none());
        assert!(tx.as_any().is::<Socket>());
        assert!(tx.send(&[0; MTU + 1]).await.is_err());
        let now = Instant::now();
        let (left, right) = tokio::join!(
            client.authenticate(tx.clone(), &offer, true, now),
            server.authenticate(rx, &answer, false, now)
        );
        let (left, right) = (left?, right?);
        let mut buf = [0; 1100];
        for size in [1, 512, 1100] {
            let data = vec![42; size];
            assert_eq!(right.write(&data, None).await?, size);
            let received = left.read(&mut buf, Some(Duration::from_secs(2))).await?;
            assert_eq!(data, &buf[..received]);
        }
        let _ = left.close().await;
        let _ = right.close().await;
        tx.close().await?;
        assert!(tx.writer.lock().unwrap().is_none());
        tx.close().await?;
        assert!(tx.send(b"closed").await.is_err());
        assert!(tx.recv(&mut buf).await.is_err());
        client.close().await;
        server.close().await;
        Ok(())
    }
}
