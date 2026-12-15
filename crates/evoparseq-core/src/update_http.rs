//! Metadata-only Windows HTTPS adapter. No download/install or media interaction.
use crate::updates::{self, Component, Outcome};
use anyhow::{ensure, Result};
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::Networking::WinHttp::*;
struct Internet(*mut c_void);
impl Internet {
    fn new(raw: *mut c_void) -> Result<Self> {
        ensure!(!raw.is_null(), "Windows HTTP handle unavailable");
        Ok(Self(raw))
    }
}
impl Drop for Internet {
    fn drop(&mut self) {
        unsafe {
            WinHttpCloseHandle(self.0);
        }
    }
}
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
fn ok(value: i32) -> Result<()> {
    ensure!(value != 0, "Windows HTTP request failed");
    Ok(())
}
pub fn check(component: Component) -> Result<Outcome> {
    updates::check_with(component, updates::version(), |page| {
        request(
            "api.github.com",
            443,
            &format!("/repos/EvoParseq/EvoParseq/releases?per_page=100&page={page}"),
            true,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        )
    })
}
fn request(host: &str, port: u16, path: &str, secure: bool, proxy: u32) -> Result<Vec<u8>> {
    unsafe {
        let session = Internet::new(WinHttpOpen(
            wide("EvoParseq-Native-Update").as_ptr(),
            proxy,
            null(),
            null(),
            0,
        ))?;
        ok(WinHttpSetTimeouts(session.0, 3000, 5000, 3000, 5000))?;
        let connection = Internet::new(WinHttpConnect(session.0, wide(host).as_ptr(), port, 0))?;
        let request = Internet::new(WinHttpOpenRequest(
            connection.0,
            wide("GET").as_ptr(),
            wide(path).as_ptr(),
            null(),
            null(),
            null(),
            if secure { WINHTTP_FLAG_SECURE } else { 0 },
        ))?;
        let flags =
            WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
        ok(WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_DISABLE_FEATURE,
            (&flags as *const u32).cast(),
            4,
        ))?;
        let headers =
            wide("Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2026-03-10\r\n");
        let started = Instant::now();
        ok(WinHttpSendRequest(
            request.0,
            headers.as_ptr(),
            (headers.len() - 1) as u32,
            null(),
            0,
            0,
            0,
        ))?;
        ok(WinHttpReceiveResponse(request.0, null_mut()))?;
        let (mut status, mut length) = (0u32, 4u32);
        ok(WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut status as *mut u32).cast(),
            &mut length,
            null_mut(),
        ))?;
        ensure!(status == 200, "GitHub release metadata unavailable");
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            ensure!(
                started.elapsed() < Duration::from_secs(15),
                "Update metadata deadline exceeded"
            );
            let mut read = 0;
            ok(WinHttpReadData(
                request.0,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                &mut read,
            ))?;
            if read == 0 {
                break;
            }
            ensure!(
                bytes.len() + read as usize <= updates::MAX_METADATA,
                "Release metadata too large"
            );
            bytes.extend_from_slice(&buffer[..read as usize]);
        }
        Ok(bytes)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    fn response(status: &str, body: Vec<u8>) -> Result<Vec<u8>> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let status = status.to_owned();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 4096];
            let size = socket.read(&mut request).unwrap();
            assert!(std::str::from_utf8(&request[..size])
                .unwrap()
                .starts_with("GET /fixture "));
            let header=format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nLocation: https://untrusted.invalid/never-follow\r\nConnection: close\r\n\r\n",body.len());
            let _ = socket.write_all(header.as_bytes());
            let _ = socket.write_all(&body);
        });
        let result = request(
            "127.0.0.1",
            address.port(),
            "/fixture",
            false,
            WINHTTP_ACCESS_TYPE_NO_PROXY,
        );
        server.join().unwrap();
        result
    }
    #[test]
    fn native_http_is_bounded_and_never_follows_release_redirects() {
        assert_eq!(response("200 OK", b"[]".to_vec()).unwrap(), b"[]");
        for status in ["302 Found", "403 Forbidden", "429 Too Many Requests"] {
            assert!(response(status, vec![]).is_err());
        }
        assert!(response("200 OK", vec![b' '; updates::MAX_METADATA + 1]).is_err());
        assert!(Internet::new(null_mut()).is_err());
        assert!(ok(0).is_err());
    }
}
