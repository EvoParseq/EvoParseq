//! Optional extension in our pinned Windows build only. Go calls attach
//! inside RawConn.Control and owns exactly one release per attachment.
use std::os::windows::io::{BorrowedSocket, RawSocket};
use webrtc_ice::socket_qos::Flow;
type Attach = unsafe extern "C" fn(usize, u64, u64, u16, u32) -> *mut Flow;
type Release = unsafe extern "C" fn(*mut Flow);
type Register = unsafe extern "C" fn(Attach, Release);

pub(super) fn register(lib: &libloading::Library) {
    crate::transport::windows_qos::observe();
    // SAFETY: versioned extension in the packaged library. Both callbacks
    // have process lifetime and registration precedes all Tailcat handles.
    unsafe {
        if let Ok(set) = lib.get::<Register>(b"tc_evo_qwave_v1") {
            set(attach, release);
        } else {
            log::info!(target:crate::diagnostics::TARGET,"qwave route=Tailcat applied=false reason=stock_library");
        }
    }
}

unsafe extern "C" fn attach(raw: usize, hi: u64, lo: u64, port: u16, scope: u32) -> *mut Flow {
    // SAFETY: borrowed for the synchronous callback only. Never close or
    // reconnect a Winsock socket owned by the Go network stack.
    let socket = unsafe { BorrowedSocket::borrow_raw(raw as RawSocket) };
    let flow = if port == 0 {
        Flow::new(&socket, true, "Tailcat/DERP")
    } else {
        Flow::udp(&socket, destination(hi, lo, port, scope), "Tailcat/UDP")
    };
    if flow.status.applied {
        Box::into_raw(Box::new(flow))
    } else {
        std::ptr::null_mut()
    }
}

fn destination(hi: u64, lo: u64, port: u16, scope: u32) -> std::net::SocketAddr {
    use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
    let ip = Ipv6Addr::from((u128::from(hi) << 64) | u128::from(lo));
    match ip.to_ipv4_mapped() {
        Some(v4) => SocketAddr::from((v4, port)),
        None => SocketAddr::V6(SocketAddrV6::new(ip, port, 0, scope)),
    }
}

unsafe extern "C" fn release(flow: *mut Flow) {
    if !flow.is_null() {
        // SAFETY: only the opaque pointer from attach is returned, once.
        drop(unsafe { Box::from_raw(flow) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsRawSocket;
    #[test]
    fn mapped_and_scoped_peers_and_borrowed_handles() {
        let lo = 0xffff_7f00_0001;
        assert_eq!(
            destination(0, lo, 3478, 0),
            "127.0.0.1:3478".parse().unwrap()
        );
        assert_eq!(
            destination(0xfe80_0000_0000_0000, 1, 3456, 9),
            "[fe80::1%9]:3456".parse().unwrap()
        );
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        unsafe {
            release(attach(socket.as_raw_socket() as usize, 0, lo, 3478, 0));
            release(attach(tcp.as_raw_socket() as usize, 0, 0, 0, 0));
            release(Box::into_raw(Box::new(Flow::default())));
            release(std::ptr::null_mut());
        }
        assert!(socket.peer_addr().is_err());
        assert!(tcp.peer_addr().is_ok());
    }
}
