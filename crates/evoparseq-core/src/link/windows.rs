//! Request media streaming on the selected Wi-Fi interface only. Optional local
//! background scan pause without location access, BSSID, network name or profile lookup.
use super::{
    monitor::{unique, Reading},
    Medium,
};
use libloading::os::windows::Library;
use std::{
    ffi::c_void,
    net::IpAddr,
    ptr::{addr_of, null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};
use windows_sys::{
    core::GUID,
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_NOT_SUPPORTED, HANDLE},
        NetworkManagement::{
            IpHelper::*,
            Ndis::IfOperStatusUp,
            WiFi::{
                wlan_intf_opcode_background_scan_enabled, wlan_intf_opcode_media_streaming_mode,
                wlan_notification_acm_connection_complete, wlan_notification_acm_scan_complete,
                wlan_notification_acm_scan_fail, L2_NOTIFICATION_DATA, WLAN_INTF_OPCODE,
                WLAN_NOTIFICATION_CALLBACK, WLAN_NOTIFICATION_SOURCE_ACM,
            },
        },
        Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_INET},
    },
};

fn matches_ip(addr: &SOCKADDR_INET, ip: IpAddr) -> bool {
    // SAFETY: the family tag selects the matching member of SOCKADDR_INET.
    unsafe {
        match (addr.si_family, ip) {
            (AF_INET, IpAddr::V4(v)) => addr.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes() == v.octets(),
            (AF_INET6, IpAddr::V6(v)) => addr.Ipv6.sin6_addr.u.Byte == v.octets(),
            _ => false,
        }
    }
}

fn interface(ip: IpAddr) -> Option<u32> {
    let mut table = null_mut();
    // SAFETY: IP Helper supplies the count and the variable-length trailing
    // table as one allocation. No references escape FreeMibTable.
    unsafe {
        if GetUnicastIpAddressTable(AF_UNSPEC, &mut table) != 0 || table.is_null() {
            return None;
        }
        let rows = std::slice::from_raw_parts(
            addr_of!((*table).Table).cast::<MIB_UNICASTIPADDRESS_ROW>(),
            (*table).NumEntries as usize,
        );
        let index = unique(
            rows.iter()
                .filter(|row| matches_ip(&row.Address, ip))
                .map(|row| row.InterfaceIndex),
        );
        FreeMibTable(table.cast());
        index
    }
}

type SetInterface = unsafe extern "system" fn(
    HANDLE,
    *const GUID,
    WLAN_INTF_OPCODE,
    u32,
    *const c_void,
    *const c_void,
) -> u32;

// WLAN AutoConfig is optional on Windows Server. Resolve only the documented
// wlanapi.h entry points, from System32, and keep them alive during callbacks.
type QueryInterface = unsafe extern "system" fn(
    HANDLE,
    *const GUID,
    WLAN_INTF_OPCODE,
    *const c_void,
    *mut u32,
    *mut *mut c_void,
    *mut i32,
) -> u32;
type Free = unsafe extern "system" fn(*mut c_void);
struct Wlan {
    scan: Option<(QueryInterface, Free)>,
    set: Option<SetInterface>,
    open: unsafe extern "system" fn(u32, *const c_void, *mut u32, *mut HANDLE) -> u32,
    close: unsafe extern "system" fn(HANDLE, *const c_void) -> u32,
    register: unsafe extern "system" fn(
        HANDLE,
        u32,
        i32,
        WLAN_NOTIFICATION_CALLBACK,
        *const c_void,
        *const c_void,
        *mut u32,
    ) -> u32,
}
impl Wlan {
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<(Wlan, Library)>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let library = Library::load_with_flags("wlanapi.dll", 0x800).ok()?;
            Some((
                Self {
                    scan: library
                        .get::<QueryInterface>(b"WlanQueryInterface\0")
                        .ok()
                        .zip(library.get::<Free>(b"WlanFreeMemory\0").ok())
                        .map(|(query, free)| (*query, *free)),
                    set: library
                        .get::<SetInterface>(b"WlanSetInterface\0")
                        .ok()
                        .map(|f| *f),
                    open: *library.get(b"WlanOpenHandle\0").ok()?,
                    close: *library.get(b"WlanCloseHandle\0").ok()?,
                    register: *library.get(b"WlanRegisterNotification\0").ok()?,
                },
                library,
            ))
        })
        .as_ref()
        .map(|(api, _)| api)
    }
}

impl Wlan {
    fn background(&self, handle: HANDLE, id: &GUID) -> Result<bool, u32> {
        let (query, free) = self.scan.ok_or(ERROR_NOT_SUPPORTED)?;
        let mut size = 0;
        let mut data = null_mut();
        // SAFETY: the BOOL returned on success belongs to WLAN, including
        // when its size is unexpected. Never retain the allocation.
        unsafe {
            let code = query(
                handle,
                id,
                wlan_intf_opcode_background_scan_enabled,
                null(),
                &mut size,
                &mut data,
                null_mut(),
            );
            if code != 0 {
                return Err(code);
            }
            if data.is_null() {
                return Err(ERROR_NOT_SUPPORTED);
            }
            let result = if size == 4 {
                Ok(data.cast::<i32>().read_unaligned() != 0)
            } else {
                Err(ERROR_NOT_SUPPORTED)
            };
            free(data);
            result
        }
    }

    fn probe(&self, rows: &[MIB_IF_ROW2]) -> Option<bool> {
        self.set?;
        self.scan?;
        let mut connected = rows
            .iter()
            .filter(|r| r.Type == IF_TYPE_IEEE80211 && r.OperStatus == IfOperStatusUp)
            .peekable();
        connected.peek()?;
        let mut handle = null_mut();
        let mut version = 0;
        // SAFETY: one read-only WLAN session for the entire snapshot.
        let status = unsafe { (self.open)(2, null(), &mut version, &mut handle) };
        if status != 0 {
            return (status == ERROR_ACCESS_DENIED).then_some(false);
        }
        let mut result = None;
        for row in connected {
            match self.background(handle, &row.InterfaceGuid) {
                Ok(_) => {
                    result = Some(true);
                    break;
                }
                Err(ERROR_ACCESS_DENIED) => result = Some(false),
                Err(_) => {}
            }
        }
        unsafe {
            (self.close)(handle, null());
        }
        result
    }
}

/// Read-only Settings probe. Some(false) denotes access denied. The actual
/// stream rechecks its selected adapter independently of this snapshot.
pub fn wifi_scan_support() -> Option<bool> {
    let api = Wlan::get()?;
    let mut table = null_mut();
    // SAFETY: GetIfTable2 owns the variable-sized rows until FreeMibTable.
    unsafe {
        if GetIfTable2(&mut table) != 0 || table.is_null() {
            return None;
        }
        let rows = std::slice::from_raw_parts(
            addr_of!((*table).Table).cast::<MIB_IF_ROW2>(),
            (*table).NumEntries as usize,
        );
        let support = api.probe(rows);
        FreeMibTable(table.cast());
        support
    }
}

struct Events {
    guid: GUID,
    seen: AtomicBool,
    connected: AtomicBool,
    completed: AtomicU32,
    failed: AtomicU32,
}

impl Events {
    fn new(guid: GUID) -> Self {
        Self {
            guid,
            seen: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            completed: AtomicU32::new(0),
            failed: AtomicU32::new(0),
        }
    }

    // The ACK path consumes the existing coalesced edge independently.
    // Counts describe notifications, not the number or duration of RF scans.
    fn take_counts(&self) -> Option<(u32, u32)> {
        let take = |counter: &AtomicU32| {
            if counter.load(Ordering::Relaxed) == 0 {
                0
            } else {
                counter.swap(0, Ordering::Relaxed)
            }
        };
        let counts = (take(&self.completed), take(&self.failed));
        (counts != (0, 0)).then_some(counts)
    }
}
fn same(a: GUID, b: GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}
unsafe extern "system" fn notify(data: *mut L2_NOTIFICATION_DATA, ctx: *mut c_void) {
    // SAFETY: registered only with a retained reference to Events.
    let (Some(d), Some(events)) = (data.as_ref(), ctx.cast::<Events>().as_ref()) else {
        return;
    };
    if d.NotificationSource != WLAN_NOTIFICATION_SOURCE_ACM || !same(events.guid, d.InterfaceGuid) {
        return;
    }
    if d.NotificationCode == wlan_notification_acm_connection_complete as u32 {
        events.connected.store(true, Ordering::Relaxed);
    } else if d.NotificationCode == wlan_notification_acm_scan_complete as u32 {
        events.completed.fetch_add(1, Ordering::Relaxed);
        events.seen.store(true, Ordering::Relaxed);
    } else if d.NotificationCode == wlan_notification_acm_scan_fail as u32 {
        events.failed.fetch_add(1, Ordering::Relaxed);
        events.seen.store(true, Ordering::Relaxed);
    }
}
struct Listener {
    api: &'static Wlan,
    handle: usize,
    events: Arc<Events>,
    registered: bool,
    requested: bool,
    scan_requested: bool,
    scan_refresh: Option<Instant>,
    last_result: Option<u32>,
    next_refresh: Instant,
}
impl Listener {
    fn register(guid: GUID, api: &'static Wlan) -> Option<Self> {
        let mut handle = null_mut();
        let mut version = 0;
        // SAFETY: owned session handle, no locks shared with the callback.
        unsafe {
            if (api.open)(2, null(), &mut version, &mut handle) != 0 {
                return None;
            }
            let events = Arc::new(Events::new(guid));
            let ctx = Arc::into_raw(events.clone());
            let registered = (api.register)(
                handle,
                WLAN_NOTIFICATION_SOURCE_ACM,
                0,
                Some(notify),
                ctx.cast(),
                null(),
                null_mut(),
            ) == 0;
            if !registered {
                // Notification access is independent of the media request.
                drop(Arc::from_raw(ctx));
            }
            Some(Self {
                api,
                handle: handle as usize,
                events,
                registered,
                requested: false,
                scan_requested: false,
                scan_refresh: None,
                last_result: None,
                next_refresh: Instant::now(),
            })
        }
    }

    fn set_media(&self, enabled: bool) -> u32 {
        self.set_bool(wlan_intf_opcode_media_streaming_mode, enabled)
    }

    fn set_bool(&self, opcode: WLAN_INTF_OPCODE, enabled: bool) -> u32 {
        let Some(set) = self.api.set else {
            return ERROR_NOT_SUPPORTED;
        };
        let value = i32::from(enabled);
        // SAFETY: WlanSetInterface synchronously consumes the documented BOOL
        // for this GUID and client handle. The reserved argument must be null.
        unsafe {
            set(
                self.handle as HANDLE,
                &self.events.guid,
                opcode,
                size_of_val(&value) as u32,
                (&raw const value).cast(),
                null(),
            )
        }
    }

    fn background(&self) -> Result<bool, u32> {
        self.api
            .background(self.handle as HANDLE, &self.events.guid)
    }

    fn pause_scans(&mut self, now: Instant, reconnected: bool) {
        if !reconnected && self.scan_refresh.is_some_and(|due| now < due) {
            return;
        }
        self.scan_refresh = Some(now + Duration::from_secs(30));
        // Disconnect clears the old per-connection request in Windows.
        if reconnected {
            self.scan_requested = false;
        }
        let before = self.background();
        match before {
            Ok(false) => {
                if !self.scan_requested {
                    log::info!(target:crate::diagnostics::TARGET,"wifi_bgscan already_disabled=true");
                }
            }
            Ok(true) => {
                let status = self.set_bool(wlan_intf_opcode_background_scan_enabled, false);
                self.scan_requested = status == 0;
                let after = self.background();
                log::info!(target:crate::diagnostics::TARGET,"wifi_bgscan request=pause status={status} enabled={after:?} reconnected={reconnected}");
                if status != 0 {
                    self.scan_refresh = Some(now + Duration::from_secs(300));
                }
            }
            Err(status) => {
                self.scan_refresh = Some(now + Duration::from_secs(300));
                log::info!(target:crate::diagnostics::TARGET,"wifi_bgscan request=query status={status}");
            }
        }
    }

    fn report_scans(&self) {
        if let Some((completed, failed)) = self.events.take_counts() {
            log::info!(target:crate::diagnostics::TARGET,
                "wifi_scan_summary completed={completed} failed={failed} last_media_request_status={:?}", self.last_result);
        }
    }

    // Called only by the existing blocking sampler. Windows clears media mode
    // on disconnect. Reassert periodically for silent roams (no MSM/location
    // permission), or on the next sample after an ACM connection notification.
    fn refresh(&mut self, now: Instant, pause: bool) -> bool {
        self.report_scans();
        let reconnected = self.events.connected.swap(false, Ordering::Relaxed);
        if pause {
            self.pause_scans(now, reconnected);
        }
        if self.last_result.is_some() && !reconnected && now < self.next_refresh {
            return true;
        }
        let status = self.set_media(true);
        if self.last_result != Some(status) || reconnected {
            log::info!(target:crate::diagnostics::TARGET,
                "wifi_media request=enable status={status} notifications={} reconnected={reconnected}",self.registered);
        }
        self.last_result = Some(status);
        self.requested |= status == 0;
        let delay = match status {
            0 => 30,
            ERROR_ACCESS_DENIED | ERROR_NOT_SUPPORTED => 300,
            ERROR_INVALID_HANDLE => {
                self.requested = false;
                return false;
            }
            _ => 5,
        };
        self.next_refresh = now + Duration::from_secs(delay);
        true
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        if self.scan_requested {
            // A query reports the aggregate state. Release only this handle's
            // request, leaving any other client's pause in force.
            match self.background() {
                Ok(false) => {
                    let status = self.set_bool(wlan_intf_opcode_background_scan_enabled, true);
                    let after = self.background();
                    log::info!(target:crate::diagnostics::TARGET,"wifi_bgscan request=release status={status} enabled={after:?}");
                }
                state => {
                    log::info!(target:crate::diagnostics::TARGET,"wifi_bgscan release_skipped enabled={state:?}")
                }
            }
        }
        // Release only our own successful request. Other WLAN clients may
        // still hold media mode on this interface.
        if self.requested {
            let status = self.set_media(false);
            log::info!(target:crate::diagnostics::TARGET,"wifi_media request=release status={status}");
        }
        // WlanCloseHandle waits for pending callbacks. If it fails, retaining
        // the callback's reference is safer than freeing live context.
        unsafe {
            if (self.api.close)(self.handle as HANDLE, null()) == 0 && self.registered {
                drop(Arc::from_raw(Arc::as_ptr(&self.events)));
            }
        }
        self.report_scans();
    }
}

#[derive(Default)]
pub(super) struct Adapter {
    pause: bool,
    listener: Option<Listener>,
    retry: Option<(GUID, Instant)>,
}
impl Adapter {
    pub(super) fn set_scan_pause(&mut self, enabled: bool) {
        self.pause = enabled;
    }
    fn update(&mut self, guid: GUID, now: Instant, api: Option<&'static Wlan>) {
        if self
            .listener
            .as_ref()
            .is_some_and(|l| !same(l.events.guid, guid))
        {
            self.listener = None;
        }
        if self
            .retry
            .is_some_and(|(id, due)| same(id, guid) && now < due)
        {
            return;
        }
        if self.listener.is_none() {
            self.listener = api.and_then(|api| Listener::register(guid, api));
        }
        if self
            .listener
            .as_mut()
            .is_some_and(|l| l.refresh(now, self.pause))
        {
            self.retry = None;
        } else {
            self.listener = None;
            self.retry = Some((guid, now + Duration::from_secs(5)));
        }
    }

    // Read only a callback flag on the ACK path. Never make a WLAN call here.
    pub fn take_scan(&self) -> bool {
        self.listener.as_ref().is_some_and(|listener| {
            let seen = &listener.events.seen;
            listener.registered
                && seen.load(Ordering::Relaxed)
                && seen.swap(false, Ordering::Relaxed)
        })
    }
    pub fn read(&mut self, ip: IpAddr) -> Option<Reading> {
        let index = interface(ip)?;
        // SAFETY: zero LUID tells GetIfEntry2 to look up InterfaceIndex.
        let mut row = MIB_IF_ROW2 {
            InterfaceIndex: index,
            ..unsafe { std::mem::zeroed() }
        };
        if unsafe { GetIfEntry2(&mut row) } != 0 {
            return None;
        }
        let medium = match row.Type {
            IF_TYPE_IEEE80211 => Medium::Wifi,
            IF_TYPE_ETHERNET_CSMACD => Medium::Wired,
            _ => Medium::Other,
        };
        if medium == Medium::Wifi {
            self.update(row.InterfaceGuid, Instant::now(), Wlan::get());
        } else {
            *self = Self::default();
        }
        let scanning = self
            .listener
            .as_ref()
            .filter(|l| l.registered)
            .map(|l| l.events.seen.swap(false, Ordering::Relaxed));
        Some(Reading {
            index,
            medium,
            drops: Some((row.InDiscards, row.OutDiscards)),
            scanning,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_selected_adapter_scan_completion_is_counted() {
        let mut data: L2_NOTIFICATION_DATA = unsafe { std::mem::zeroed() };
        data.NotificationSource = WLAN_NOTIFICATION_SOURCE_ACM;
        data.NotificationCode = wlan_notification_acm_scan_complete as u32;
        let events = Events::new(data.InterfaceGuid);
        let ctx = (&raw const events).cast_mut().cast();
        unsafe {
            notify(&mut data, ctx);
        }
        assert!(events.seen.swap(false, Ordering::Relaxed));
        assert_eq!(events.take_counts(), Some((1, 0)));
        assert_eq!(events.take_counts(), None);
        data.InterfaceGuid.data1 = 1;
        unsafe {
            notify(&mut data, ctx);
        }
        assert!(!events.seen.load(Ordering::Relaxed));
        data.InterfaceGuid = events.guid;
        data.NotificationCode = wlan_notification_acm_connection_complete as u32;
        unsafe {
            notify(&mut data, ctx);
        }
        assert!(events.connected.load(Ordering::Relaxed));
        assert!(!events.seen.load(Ordering::Relaxed));
        data.NotificationCode = 0;
        unsafe {
            notify(&mut data, ctx);
        }
        assert!(!events.seen.load(Ordering::Relaxed));
        data.NotificationCode = wlan_notification_acm_scan_fail as u32;
        assert_eq!(events.take_counts(), None);
        unsafe {
            notify(&mut data, ctx);
            notify(&mut data, ctx);
            data.NotificationCode = wlan_notification_acm_scan_complete as u32;
            notify(&mut data, ctx);
        }
        assert_eq!(events.take_counts(), Some((1, 2)));
        assert_eq!(events.take_counts(), None);
        assert!(events.seen.load(Ordering::Relaxed));
    }

    #[test]
    fn registration_owns_callback_until_close_and_releases_on_error() {
        static CLOSED: AtomicU32 = AtomicU32::new(0);
        unsafe extern "system" fn open(
            _: u32,
            _: *const c_void,
            _: *mut u32,
            h: *mut HANDLE,
        ) -> u32 {
            *h = std::ptr::dangling_mut();
            0
        }
        unsafe extern "system" fn close(_: HANDLE, _: *const c_void) -> u32 {
            CLOSED.fetch_add(1, Ordering::Relaxed);
            0
        }
        unsafe extern "system" fn register(
            _: HANDLE,
            source: u32,
            _: i32,
            callback: WLAN_NOTIFICATION_CALLBACK,
            ctx: *const c_void,
            _: *const c_void,
            _: *mut u32,
        ) -> u32 {
            let Some(callback) = callback else {
                return 1;
            };
            let mut data: L2_NOTIFICATION_DATA = std::mem::zeroed();
            data.NotificationSource = source;
            data.NotificationCode = wlan_notification_acm_scan_complete as u32;
            callback(&mut data, ctx.cast_mut());
            u32::from(!(*ctx.cast::<Events>()).seen.load(Ordering::Relaxed))
        }
        static API: Wlan = Wlan {
            scan: None,
            set: None,
            open,
            register,
            close,
        };
        let mut id: GUID = unsafe { std::mem::zeroed() };
        let listener = Listener::register(id, &API).unwrap();
        let weak = Arc::downgrade(&listener.events);
        assert!(listener.events.seen.load(Ordering::Relaxed));
        let adapter = Adapter {
            pause: false,
            listener: Some(listener),
            retry: None,
        };
        assert!(adapter.take_scan());
        assert!(!adapter.take_scan());
        drop(adapter);
        assert!(weak.upgrade().is_none());
        id.data1 = 1;
        let unregistered = Listener::register(id, &API).unwrap();
        assert!(!unregistered.registered);
        assert_eq!(Arc::strong_count(&unregistered.events), 1);
        assert_eq!(unregistered.set_media(true), ERROR_NOT_SUPPORTED);
        drop(unregistered);
        assert_eq!(CLOSED.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn media_is_scoped_to_the_selected_handle_and_rearmed_off_the_ack_path() {
        static SCANNING: AtomicBool = AtomicBool::new(true);
        static WRITES: AtomicU32 = AtomicU32::new(0);
        static READS: AtomicU32 = AtomicU32::new(0);
        static READ_ERROR: AtomicU32 = AtomicU32::new(0);
        static STATUS: AtomicU32 = AtomicU32::new(0);
        unsafe extern "system" fn query(
            _: HANDLE,
            _: *const GUID,
            op: WLAN_INTF_OPCODE,
            _: *const c_void,
            len: *mut u32,
            data: *mut *mut c_void,
            _: *mut i32,
        ) -> u32 {
            if op != wlan_intf_opcode_background_scan_enabled {
                return ERROR_NOT_SUPPORTED;
            }
            let status = READ_ERROR.load(Ordering::Relaxed);
            if status != 0 {
                return status;
            }
            READS.fetch_add(1, Ordering::Relaxed);
            *len = 4;
            *data = Box::into_raw(Box::new(i32::from(SCANNING.load(Ordering::Relaxed)))).cast();
            0
        }
        unsafe extern "system" fn free(data: *mut c_void) {
            drop(Box::from_raw(data.cast::<i32>()));
        }
        static ENABLED: AtomicU32 = AtomicU32::new(0);
        static RELEASED: AtomicU32 = AtomicU32::new(0);
        static CLOSED: AtomicU32 = AtomicU32::new(0);
        unsafe extern "system" fn open(
            _: u32,
            _: *const c_void,
            _: *mut u32,
            h: *mut HANDLE,
        ) -> u32 {
            *h = std::ptr::dangling_mut();
            0
        }
        unsafe extern "system" fn close(_: HANDLE, _: *const c_void) -> u32 {
            CLOSED.fetch_add(1, Ordering::Relaxed);
            0
        }
        unsafe extern "system" fn register(
            _: HANDLE,
            _: u32,
            _: i32,
            _: WLAN_NOTIFICATION_CALLBACK,
            _: *const c_void,
            _: *const c_void,
            _: *mut u32,
        ) -> u32 {
            ERROR_ACCESS_DENIED
        }
        unsafe extern "system" fn set(
            h: HANDLE,
            guid: *const GUID,
            op: WLAN_INTF_OPCODE,
            len: u32,
            value: *const c_void,
            reserved: *const c_void,
        ) -> u32 {
            if h.is_null()
                || guid.is_null()
                || (*guid).data1 == 0
                || (op != wlan_intf_opcode_media_streaming_mode
                    && op != wlan_intf_opcode_background_scan_enabled)
                || len != 4
                || value.is_null()
                || !reserved.is_null()
            {
                return ERROR_NOT_SUPPORTED;
            }
            if op == wlan_intf_opcode_background_scan_enabled {
                WRITES.fetch_add(1, Ordering::Relaxed);
                let status = STATUS.load(Ordering::Relaxed);
                if status == 0 {
                    SCANNING.store(*value.cast::<i32>() != 0, Ordering::Relaxed);
                }
                return status;
            }
            if *value.cast::<i32>() == 1 {
                ENABLED.fetch_add(1, Ordering::Relaxed);
            } else {
                RELEASED.fetch_add(1, Ordering::Relaxed);
            }
            STATUS.load(Ordering::Relaxed)
        }
        static API: Wlan = Wlan {
            scan: Some((query, free)),
            open,
            register,
            close,
            set: Some(set),
        };
        let mut adapter = Adapter::default();
        let mut guid: GUID = unsafe { std::mem::zeroed() };
        guid.data1 = 1;
        let now = Instant::now();
        let at = |s| now + Duration::from_secs(s);
        adapter.update(guid, at(0), None);
        adapter.update(guid, at(4), Some(&API));
        assert!(adapter.listener.is_none());
        adapter.update(guid, at(5), Some(&API));
        adapter.update(guid, at(34), Some(&API));
        assert_eq!(ENABLED.load(Ordering::Relaxed), 1);
        adapter.update(guid, at(35), Some(&API));
        adapter
            .listener
            .as_ref()
            .unwrap()
            .events
            .connected
            .store(true, Ordering::Relaxed);
        adapter.update(guid, at(36), Some(&API));
        assert_eq!(ENABLED.load(Ordering::Relaxed), 3);
        guid.data1 = 2;
        STATUS.store(ERROR_ACCESS_DENIED, Ordering::Relaxed);
        adapter.update(guid, at(37), Some(&API));
        assert_eq!(RELEASED.load(Ordering::Relaxed), 1);
        adapter.update(guid, at(336), Some(&API));
        assert_eq!(ENABLED.load(Ordering::Relaxed), 4);
        STATUS.store(5023, Ordering::Relaxed);
        adapter.update(guid, at(337), Some(&API));
        adapter.update(guid, at(341), Some(&API));
        assert_eq!(ENABLED.load(Ordering::Relaxed), 5);
        STATUS.store(ERROR_INVALID_HANDLE, Ordering::Relaxed);
        adapter.update(guid, at(342), Some(&API));
        assert!(adapter.listener.is_none());
        assert_eq!(RELEASED.load(Ordering::Relaxed), 1);
        STATUS.store(0, Ordering::Relaxed);
        adapter.update(guid, at(347), Some(&API));
        STATUS.store(ERROR_INVALID_HANDLE, Ordering::Relaxed);
        adapter.update(guid, at(377), Some(&API));
        assert!(adapter.listener.is_none());
        assert_eq!(RELEASED.load(Ordering::Relaxed), 1);
        STATUS.store(0, Ordering::Relaxed);
        adapter.update(guid, at(382), Some(&API));
        drop(adapter);
        assert_eq!(RELEASED.load(Ordering::Relaxed), 2);
        assert_eq!(CLOSED.load(Ordering::Relaxed), 4);
        assert_eq!(READS.load(Ordering::Relaxed), 0);
        assert_eq!(WRITES.load(Ordering::Relaxed), 0);

        let mut row: MIB_IF_ROW2 = unsafe { std::mem::zeroed() };
        row.InterfaceGuid = guid;
        row.OperStatus = IfOperStatusUp;
        row.Type = IF_TYPE_ETHERNET_CSMACD;
        assert_eq!(API.probe(std::slice::from_ref(&row)), None);
        row.Type = IF_TYPE_IEEE80211;
        for (error, expected) in [
            (ERROR_ACCESS_DENIED, Some(false)),
            (ERROR_NOT_SUPPORTED, None),
            (0, Some(true)),
        ] {
            READ_ERROR.store(error, Ordering::Relaxed);
            assert_eq!(API.probe(std::slice::from_ref(&row)), expected);
        }
        assert_eq!(WRITES.load(Ordering::Relaxed), 0);
        let start = || {
            let mut adapter = Adapter::default();
            adapter.set_scan_pause(true);
            adapter.update(guid, now, Some(&API));
            adapter
        };
        let mut guarded = start();
        assert!(!SCANNING.load(Ordering::Relaxed));
        assert_eq!(READS.load(Ordering::Relaxed), 3);
        guarded.update(guid, at(1), Some(&API));
        guarded.update(guid, at(31), Some(&API));
        assert_eq!(WRITES.load(Ordering::Relaxed), 1);
        SCANNING.store(true, Ordering::Relaxed);
        guarded
            .listener
            .as_ref()
            .unwrap()
            .events
            .connected
            .store(true, Ordering::Relaxed);
        guarded.update(guid, at(32), Some(&API));
        assert!(!SCANNING.load(Ordering::Relaxed));
        drop(guarded);
        assert!(SCANNING.load(Ordering::Relaxed));
        assert_eq!(WRITES.load(Ordering::Relaxed), 3);

        SCANNING.store(false, Ordering::Relaxed);
        drop(start());
        assert!(!SCANNING.load(Ordering::Relaxed));
        SCANNING.store(true, Ordering::Relaxed);
        READ_ERROR.store(ERROR_ACCESS_DENIED, Ordering::Relaxed);
        drop(start());
        assert_eq!(WRITES.load(Ordering::Relaxed), 3);
        READ_ERROR.store(0, Ordering::Relaxed);
        STATUS.store(ERROR_ACCESS_DENIED, Ordering::Relaxed);
        drop(start());
        assert_eq!(WRITES.load(Ordering::Relaxed), 4);
        assert!(SCANNING.load(Ordering::Relaxed));
        STATUS.store(0, Ordering::Relaxed);
        let reset = start();
        SCANNING.store(true, Ordering::Relaxed);
        drop(reset);
        assert_eq!(WRITES.load(Ordering::Relaxed), 5);
        let mut roamed = start();
        roamed
            .listener
            .as_ref()
            .unwrap()
            .events
            .connected
            .store(true, Ordering::Relaxed);
        roamed.update(guid, at(2), Some(&API));
        drop(roamed);
        assert_eq!(WRITES.load(Ordering::Relaxed), 6);
        assert!(!SCANNING.load(Ordering::Relaxed));
        READ_ERROR.store(ERROR_ACCESS_DENIED, Ordering::Relaxed);
        let closed = CLOSED.load(Ordering::Relaxed);
        assert_eq!(API.probe(&[row, row]), Some(false));
        assert_eq!(CLOSED.load(Ordering::Relaxed), closed + 1);
    }

    #[test]
    fn optional_wlan_api_is_not_needed_for_loopback() {
        // Resolve optional exports without registering on any real WLAN.
        let _ = Wlan::get();
        let mut adapter = Adapter::default();
        for ip in [
            IpAddr::from([127, 0, 0, 1]),
            IpAddr::from(std::net::Ipv6Addr::LOCALHOST),
        ] {
            if let Some(row) = adapter.read(ip) {
                assert_eq!(row.medium, Medium::Other);
                assert!(row.scanning.is_none());
            }
        }
        assert!(adapter.read(IpAddr::from([192, 0, 2, 255])).is_none());
    }
}
