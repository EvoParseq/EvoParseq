//! Optional platform socket marking, once per socket. No shaping or probing.
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub requested: bool,
    pub applied: bool,
    pub configured_dscp: Option<u32>,
    pub configured_l2: Option<u32>,
    pub error: Option<u32>,
    #[cfg(target_os = "linux")]
    pub linux: linux::Status,
}
#[derive(Debug, Default)]
pub struct Flow {
    pub status: Status,
    #[cfg(windows)]
    handle: usize,
}
// The optional observer receives one setup result, never packet/frame events.
static OBSERVER: OnceLock<fn(&str, Status)> = OnceLock::new();
pub fn observe(observer: fn(&str, Status)) {
    let _ = OBSERVER.set(observer);
}
impl Flow {
    #[cfg(windows)]
    pub fn new(
        socket: &impl std::os::windows::io::AsRawSocket,
        requested: bool,
        transport: &str,
    ) -> Self {
        let flow = windows::create(
            socket,
            None,
            Status {
                requested,
                ..Status::default()
            },
        );
        flow.report(transport);
        flow
    }
    /// Mark only datagrams addressed to this peer. ICE sockets must stay
    /// unconnected so that connectivity checks from other peers still arrive.
    #[cfg(windows)]
    pub fn udp(
        socket: &impl std::os::windows::io::AsRawSocket,
        peer: std::net::SocketAddr,
        transport: &str,
    ) -> Self {
        let flow = windows::create(
            socket,
            Some(peer),
            Status {
                requested: true,
                ..Status::default()
            },
        );
        flow.report(transport);
        flow
    }
    #[cfg(target_os = "linux")]
    pub fn new(socket: &impl std::os::fd::AsRawFd, requested: bool, transport: &str) -> Self {
        let flow = Self {
            status: linux::create(socket, requested),
        };
        flow.report(transport);
        flow
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    pub fn new<T>(_socket: &T, requested: bool, transport: &str) -> Self {
        // Other platforms keep their existing no-op policy.
        let flow = Self {
            status: Status {
                requested,
                ..Status::default()
            },
        };
        flow.report(transport);
        flow
    }
    fn report(&self, transport: &str) {
        if self.status.requested
            && let Some(observer) = OBSERVER.get()
        {
            observer(transport, self.status);
        }
    }
}
#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{ffi::c_void, os::windows::io::AsRawSocket, sync::OnceLock};
    use windows_sys::Win32::{Foundation::GetLastError, System::LibraryLoader::*};
    type Handle = *mut c_void;
    #[repr(C)]
    struct Version {
        major: u16,
        minor: u16,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Priority {
        dscp: u32,
        _nonconformant_dscp: u32,
        l2: u32,
        _nonconformant_l2: u32,
    }
    type Create = unsafe extern "system" fn(*const Version, *mut Handle) -> i32;
    type Add = unsafe extern "system" fn(Handle, usize, *const c_void, i32, u32, *mut u32) -> i32;
    type Query = unsafe extern "system" fn(
        Handle,
        u32,
        i32,
        *mut u32,
        *mut Priority,
        u32,
        *mut c_void,
    ) -> i32;
    type Close = unsafe extern "system" fn(Handle) -> i32;
    struct Api {
        create: Create,
        add: Add,
        query: Query,
        close: Close,
    }
    fn api() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let name: Vec<_> = "qwave.dll\0".encode_utf16().collect();
            // Only the system library; successful resolution lives for the process.
            let library = LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if library.is_null() {
                return None;
            }
            let found = (|| {
                Some(Api {
                    create: std::mem::transmute::<unsafe extern "system" fn() -> isize, Create>(
                        GetProcAddress(library, c"QOSCreateHandle".as_ptr().cast())?,
                    ),
                    add: std::mem::transmute::<unsafe extern "system" fn() -> isize, Add>(
                        GetProcAddress(library, c"QOSAddSocketToFlow".as_ptr().cast())?,
                    ),
                    query: std::mem::transmute::<unsafe extern "system" fn() -> isize, Query>(
                        GetProcAddress(library, c"QOSQueryFlow".as_ptr().cast())?,
                    ),
                    close: std::mem::transmute::<unsafe extern "system" fn() -> isize, Close>(
                        GetProcAddress(library, c"QOSCloseHandle".as_ptr().cast())?,
                    ),
                })
            })();
            if found.is_none() {
                windows_sys::Win32::Foundation::FreeLibrary(library);
            }
            found
        })
        .as_ref()
    }
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR_INET};

    fn destination(peer: std::net::SocketAddr) -> SOCKADDR_INET {
        let mut addr = SOCKADDR_INET::default();
        // SAFETY: start from zeroed storage and populate a single union arm
        // matching the family. Ports and addresses are in network byte order.
        unsafe {
            match peer {
                std::net::SocketAddr::V4(v4) => {
                    let a = &mut addr.Ipv4;
                    a.sin_family = AF_INET;
                    a.sin_port = v4.port().to_be();
                    a.sin_addr.S_un.S_addr = u32::from_ne_bytes(v4.ip().octets());
                }
                std::net::SocketAddr::V6(v6) => {
                    let a = &mut addr.Ipv6;
                    a.sin6_family = AF_INET6;
                    a.sin6_port = v6.port().to_be();
                    a.sin6_addr.u.Byte = v6.ip().octets();
                    a.Anonymous.sin6_scope_id = v6.scope_id();
                }
            }
        }
        addr
    }

    impl Api {
        fn priority(&self, handle: Handle, id: u32) -> Result<Priority, u32> {
            const QOS_QUERY_PACKET_PRIORITY: i32 = 1;
            let mut priority = Priority::default();
            let mut size = std::mem::size_of_val(&priority) as u32;
            // SAFETY: issued synchronously for a live flow on this handle.
            unsafe {
                if (self.query)(
                    handle,
                    id,
                    QOS_QUERY_PACKET_PRIORITY,
                    &mut size,
                    &mut priority,
                    0,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return Err(GetLastError());
                }
            }
            priority.checked(size)
        }
    }

    impl Priority {
        fn checked(self, bytes: u32) -> Result<Self, u32> {
            if bytes as usize != std::mem::size_of::<Self>() {
                return Err(windows_sys::Win32::Foundation::ERROR_INVALID_DATA);
            }
            Ok(self)
        }
    }

    #[test]
    fn incomplete_priority_is_unknown() {
        let size = std::mem::size_of::<Priority>() as u32;
        assert!(Priority::default().checked(size - 1).is_err());
        assert!(Priority::default().checked(size).is_ok());
    }

    pub(super) fn create(
        socket: &impl AsRawSocket,
        peer: Option<std::net::SocketAddr>,
        status: Status,
    ) -> Flow {
        let mut flow = Flow { status, handle: 0 };
        if !flow.status.requested {
            return flow;
        }
        let Some(api) = api() else {
            flow.status.error = Some(126);
            return flow;
        };
        unsafe {
            let mut handle = std::ptr::null_mut();
            if (api.create)(&Version { major: 1, minor: 0 }, &mut handle) == 0 {
                flow.status.error = Some(GetLastError());
                return flow;
            }
            flow.handle = handle as usize;
            let mut id = 0;
            let addr = peer.map(destination);
            // Connected TCP needs no destination. Unconnected UDP requires one.
            // AudioVideo=3; NON_ADAPTIVE=2: no path probes or bandwidth shaping.
            if (api.add)(
                handle,
                socket.as_raw_socket() as usize,
                addr.as_ref()
                    .map_or(std::ptr::null(), |a| std::ptr::from_ref(a).cast()),
                3,
                2,
                &mut id,
            ) == 0
            {
                flow.status.error = Some(GetLastError());
                return flow;
            }
            flow.status.applied = true;
            match api.priority(handle, id) {
                Ok(priority) => {
                    flow.status.configured_dscp = Some(priority.dscp);
                    flow.status.configured_l2 = Some(priority.l2);
                }
                Err(error) => flow.status.error = Some(error),
            }
        }
        flow
    }
    impl Drop for Flow {
        fn drop(&mut self) {
            if self.handle != 0
                && let Some(api) = api()
            {
                // Closing the handle removes its flow; the socket stays owned by its stream.
                unsafe {
                    (api.close)(self.handle as Handle);
                }
            }
        }
    }

    #[test]
    fn udp_destinations_preserve_port_address_and_scope() {
        let v4 = destination("192.0.2.7:3478".parse().unwrap());
        let v6 = destination("[fe80::a%4]:5001".parse().unwrap());
        unsafe {
            assert_eq!(v4.Ipv4.sin_family, AF_INET);
            assert_eq!(v4.Ipv4.sin_port.to_ne_bytes(), [0x0d, 0x96]);
            assert_eq!(v4.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes(), [192, 0, 2, 7]);
            assert_eq!(v6.Ipv6.sin6_family, AF_INET6);
            assert_eq!(v6.Ipv6.sin6_port.to_ne_bytes(), [0x13, 0x89]);
            assert_eq!(v6.Ipv6.Anonymous.sin6_scope_id, 4);
            assert_eq!(
                v6.Ipv6.sin6_addr.u.Byte,
                "fe80::a".parse::<std::net::Ipv6Addr>().unwrap().octets()
            );
        }
    }

    #[test]
    fn optional_udp_marking_never_connects_or_owns_the_socket() {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = peer.local_addr().unwrap();
        let flow = Flow::udp(&socket, addr, "fixture");
        assert!(flow.status.requested);
        assert!(flow.status.applied || flow.status.error.is_some());
        assert!(socket.peer_addr().is_err());
        drop(flow);
        assert_eq!(socket.send_to(b"x", addr).unwrap(), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_and_optional_marking_preserve_connected_io() {
        use std::{
            io::{Read, Write},
            net::{TcpListener, TcpStream},
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        for requested in [false, true] {
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (mut server, _) = listener.accept().unwrap();
            client
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            server
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let flow = Flow::new(&client, requested, "fixture");
            assert_eq!(flow.status.requested, requested);
            if !requested {
                assert_eq!(flow.status, Status::default());
            }
            client.write_all(b"q").unwrap();
            let mut byte = [0];
            server.read_exact(&mut byte).unwrap();
            assert_eq!(&byte, b"q");
            drop(flow); // closes only its own QOS handle, never the TCP socket
            server.write_all(b"s").unwrap();
            client.read_exact(&mut byte).unwrap();
            assert_eq!(&byte, b"s");
        }
    }
}
