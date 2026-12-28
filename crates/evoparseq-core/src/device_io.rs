//! Synchronous, handle-scoped Rubylight control requests.
use anyhow::{ensure, Result};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Devices::DeviceAndDriverInstallation::*, Foundation::*, Storage::FileSystem::*,
    System::IO::DeviceIoControl,
};
pub(crate) struct Device(OwnedHandle);
fn path(list: &[u16]) -> Result<&[u16]> {
    let n = list.iter().position(|v| *v == 0).unwrap_or(list.len());
    ensure!(
        n > 0 && list.get(n + 1) == Some(&0),
        "missing or ambiguous Rubylight device"
    );
    Ok(&list[..=n])
}
impl Device {
    pub fn open(id: u128) -> Result<Self> {
        Self::open_for(id, None)
    }
    pub fn open_for(id: u128, instance: Option<&[u16]>) -> Result<Self> {
        ensure!(
            instance.is_none_or(|v| v.len() > 1
                && v.last() == Some(&0)
                && !v[..v.len() - 1].contains(&0)),
            "invalid PnP instance"
        );
        let filter = instance.map_or(null(), |v| v.as_ptr());
        let guid = windows_sys::core::GUID::from_u128(id);
        let mut size = 0;
        // SAFETY: CM reports UTF-16 code units. A topology race fails closed.
        unsafe {
            ensure!(
                CM_Get_Device_Interface_List_SizeW(
                    &mut size,
                    &guid,
                    filter,
                    CM_GET_DEVICE_INTERFACE_LIST_PRESENT
                ) == CR_SUCCESS
                    && (2..=65536).contains(&size),
                "Rubylight driver unavailable"
            );
            let mut buf = vec![0u16; size as usize];
            ensure!(
                CM_Get_Device_Interface_ListW(
                    &guid,
                    filter,
                    buf.as_mut_ptr(),
                    size,
                    CM_GET_DEVICE_INTERFACE_LIST_PRESENT
                ) == CR_SUCCESS,
                "Rubylight interface changed"
            );
            let handle = CreateFileW(
                path(&buf)?.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error().into());
            }
            Ok(Self(OwnedHandle::from_raw_handle(handle)))
        }
    }
    pub fn call<const N: usize>(&self, code: u32, input: &[u8]) -> Result<[u8; N]> {
        let mut reply = [0; N];
        let mut bytes = 0;
        let start = std::time::Instant::now();
        // SAFETY: the handle is synchronous and both buffers stay live through the call.
        let ok = unsafe {
            DeviceIoControl(
                self.0.as_raw_handle(),
                code,
                if input.is_empty() {
                    null()
                } else {
                    input.as_ptr().cast()
                },
                input.len() as u32,
                if N == 0 {
                    null_mut()
                } else {
                    reply.as_mut_ptr().cast()
                },
                N as u32,
                &mut bytes,
                null_mut(),
            )
        };
        // Preserve the OS error before timing or logging can change it.
        let error = (ok == 0).then(io::Error::last_os_error);
        let elapsed = start.elapsed();
        if elapsed >= std::time::Duration::from_millis(8) {
            log::warn!(target:crate::diagnostics::TARGET,"driver_call slow_ioctl={code} elapsed_us={} failed={}",elapsed.as_micros(),error.is_some());
        }
        if let Some(error) = error {
            return Err(error.into());
        }
        ensure!(bytes as usize == N, "unexpected Rubylight reply size");
        Ok(reply)
    }
    pub fn send(&self, code: u32, input: &[u8]) -> Result<()> {
        self.call::<0>(code, input).map(|_| ())
    }
}
#[test]
fn unique_terminated_path_only() {
    for invalid in [&[][..], &[0], &[65], &[0, 65, 0], &[65, 0, 66, 0]] {
        assert!(Device::open_for(0, Some(invalid)).is_err());
    }
    assert_eq!(path(&[65, 66, 0, 0]).unwrap(), [65, 66, 0]);
    for bad in [&[][..], &[0], &[0, 0], &[65], &[65, 0], &[65, 0, 66, 0, 0]] {
        assert!(path(bad).is_err());
    }
}
