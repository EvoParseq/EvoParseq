//! Adapter statistics and passive WLAN notifications only. No scan request,
//! BSSID, network name or profile lookup.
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
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
};
use windows_sys::{
    core::GUID,
    Win32::{
        Foundation::HANDLE,
        NetworkManagement::{
            IpHelper::*,
            WiFi::{
                wlan_notification_acm_scan_complete, wlan_notification_acm_scan_fail,
                L2_NOTIFICATION_DATA, WLAN_NOTIFICATION_CALLBACK, WLAN_NOTIFICATION_SOURCE_ACM,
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

// WLAN AutoConfig is optional on Windows Server. Resolve only the documented
// wlanapi.h entry points, from System32, and keep them alive during callbacks.
struct Wlan {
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

struct Events {
    guid: GUID,
    seen: AtomicBool,
}
fn same(a: GUID, b: GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}
unsafe extern "system" fn notify(data: *mut L2_NOTIFICATION_DATA, ctx: *mut c_void) {
    // SAFETY: registered only with a retained reference to Events.
    let (Some(d), Some(events)) = (data.as_ref(), ctx.cast::<Events>().as_ref()) else {
        return;
    };
    if d.NotificationSource == WLAN_NOTIFICATION_SOURCE_ACM
        && [
            wlan_notification_acm_scan_complete as u32,
            wlan_notification_acm_scan_fail as u32,
        ]
        .contains(&d.NotificationCode)
        && same(events.guid, d.InterfaceGuid)
    {
        events.seen.store(true, Ordering::Relaxed);
    }
}
struct Listener {
    api: &'static Wlan,
    handle: usize,
    events: Arc<Events>,
}
impl Listener {
    fn start(guid: GUID) -> Option<Self> {
        Self::register(guid, Wlan::get()?)
    }
    fn register(guid: GUID, api: &'static Wlan) -> Option<Self> {
        let mut handle = null_mut();
        let mut version = 0;
        // SAFETY: owned session handle, no locks shared with the callback.
        unsafe {
            if (api.open)(2, null(), &mut version, &mut handle) != 0 {
                return None;
            }
            let events = Arc::new(Events {
                guid,
                seen: AtomicBool::new(false),
            });
            let ctx = Arc::into_raw(events.clone());
            if (api.register)(
                handle,
                WLAN_NOTIFICATION_SOURCE_ACM,
                0,
                Some(notify),
                ctx.cast(),
                null(),
                null_mut(),
            ) != 0
            {
                (api.close)(handle, null());
                drop(Arc::from_raw(ctx));
                return None;
            }
            Some(Self {
                api,
                handle: handle as usize,
                events,
            })
        }
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        // WlanCloseHandle waits for pending callbacks. If it fails, retaining
        // the callback's reference is safer than freeing live context.
        unsafe {
            if (self.api.close)(self.handle as HANDLE, null()) == 0 {
                drop(Arc::from_raw(Arc::as_ptr(&self.events)));
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Adapter {
    listener: Option<Listener>,
    attempted: Option<GUID>,
}
impl Adapter {
    // Read only a callback flag on the ACK path. Never make a WLAN call here.
    pub fn take_scan(&self) -> bool {
        self.listener.as_ref().is_some_and(|listener| {
            let seen = &listener.events.seen;
            seen.load(Ordering::Relaxed) && seen.swap(false, Ordering::Relaxed)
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
        if medium != Medium::Wifi {
            self.listener = None;
            self.attempted = None;
        } else if !self.attempted.is_some_and(|id| same(id, row.InterfaceGuid)) {
            self.listener = Listener::start(row.InterfaceGuid);
            self.attempted = Some(row.InterfaceGuid);
        }
        let scanning = self
            .listener
            .as_ref()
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
        let events = Events {
            guid: data.InterfaceGuid,
            seen: AtomicBool::new(false),
        };
        let ctx = (&raw const events).cast_mut().cast();
        unsafe {
            notify(&mut data, ctx);
        }
        assert!(events.seen.swap(false, Ordering::Relaxed));
        data.InterfaceGuid.data1 = 1;
        unsafe {
            notify(&mut data, ctx);
        }
        assert!(!events.seen.load(Ordering::Relaxed));
        data.InterfaceGuid = events.guid;
        data.NotificationCode = 0;
        unsafe {
            notify(&mut data, ctx);
        }
        assert!(!events.seen.load(Ordering::Relaxed));
        data.NotificationCode = wlan_notification_acm_scan_fail as u32;
        unsafe {
            notify(&mut data, ctx);
        }
        assert!(events.seen.load(Ordering::Relaxed));
    }

    #[test]
    fn registration_owns_callback_until_close_and_releases_on_error() {
        use std::sync::atomic::AtomicU32;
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
            open,
            register,
            close,
        };
        let mut id: GUID = unsafe { std::mem::zeroed() };
        let listener = Listener::register(id, &API).unwrap();
        let weak = Arc::downgrade(&listener.events);
        assert!(listener.events.seen.load(Ordering::Relaxed));
        let adapter = Adapter {
            listener: Some(listener),
            attempted: Some(id),
        };
        assert!(adapter.take_scan());
        assert!(!adapter.take_scan());
        drop(adapter);
        assert!(weak.upgrade().is_none());
        id.data1 = 1;
        assert!(Listener::register(id, &API).is_none());
        assert_eq!(CLOSED.load(Ordering::Relaxed), 2);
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
