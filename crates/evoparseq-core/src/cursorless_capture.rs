//! Cursor-free monitor capture through documented Windows Graphics Capture.
//! Original BGRA surfaces feed the existing NV12 conversion. No CPU pixels.
use anyhow::{ensure, Result};
use windows::{
    core::Interface,
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Graphics::{
            Direct3D11::{ID3D11Device, ID3D11Texture2D},
            Dxgi::IDXGIDevice,
            Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO},
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
        },
    },
};
pub(crate) struct Apartment(std::marker::PhantomData<std::rc::Rc<()>>);
impl Apartment {
    pub(crate) fn open() -> Result<Self> {
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        Ok(Self(Default::default()))
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            RoUninitialize();
        }
    }
}
pub struct Capture {
    arrived: std::sync::Arc<Arrival>,
    token: Option<i64>,
    closed_token: Option<i64>,
    item: GraphicsCaptureItem,
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    size: SizeInt32,
    _apartment: Apartment,
}
pub struct Frame(pub Direct3D11CaptureFrame);
impl Drop for Frame {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}
impl Capture {
    pub fn open(device: &ID3D11Device, monitor: HMONITOR) -> Result<Self> {
        // Reject absent/stale handles before WinRT can select a default source.
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        ensure!(
            !monitor.0.is_null() && unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool(),
            "invalid monitor handle"
        );
        let apartment = Apartment::open()?;
        let factory: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { factory.CreateForMonitor(monitor)? };
        let size = item.Size()?;
        ensure!(size.Width > 0 && size.Height > 0, "empty monitor");
        let dxgi: IDXGIDevice = device.cast()?;
        let runtime: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &runtime,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let session = match pool.CreateCaptureSession(&item) {
            Ok(s) => s,
            Err(e) => {
                let _ = pool.Close();
                return Err(e.into());
            }
        };
        let mut capture = Self {
            arrived: std::sync::Arc::new(Arrival::default()),
            token: None,
            closed_token: None,
            item,
            session,
            pool,
            size,
            _apartment: apartment,
        };
        let event = capture.arrived.clone();
        capture.token = Some(capture.pool.FrameArrived(
            &windows::Foundation::TypedEventHandler::<
                Direct3D11CaptureFramePool,
                windows::core::IInspectable,
            >::new(move |_, _| {
                event.signal();
                Ok(())
            }),
        )?);
        let closed = capture.arrived.clone();
        capture.closed_token = Some(capture.item.Closed(
            &windows::Foundation::TypedEventHandler::<
                GraphicsCaptureItem,
                windows::core::IInspectable,
            >::new(move |_, _| {
                closed.close();
                Ok(())
            }),
        )?);
        capture.session.SetIsCursorCaptureEnabled(false)?;
        capture.session.StartCapture()?;
        Ok(capture)
    }
    pub fn next(&self, nonblocking: bool) -> Result<Option<(Frame, ID3D11Texture2D)>> {
        if !nonblocking {
            self.arrived.wait(std::time::Duration::from_millis(100));
        }
        ensure!(
            !self
                .arrived
                .closed
                .load(std::sync::atomic::Ordering::Acquire),
            "capture source closed"
        );
        let mut latest = None;
        for _ in 0..2 {
            match self.pool.TryGetNextFrame() {
                Ok(f) => latest = Some(Frame(f)),
                Err(e) if e.code() == windows::core::HRESULT(0x80004003u32 as i32) => break,
                Err(e) => return Err(e.into()),
            }
        }
        let Some(frame) = latest else { return Ok(None) };
        let size = frame.0.ContentSize()?;
        ensure!(size == self.size, "monitor geometry changed");
        let access: IDirect3DDxgiInterfaceAccess = frame.0.Surface()?.cast()?;
        let texture = unsafe { access.GetInterface::<ID3D11Texture2D>()? };
        Ok(Some((frame, texture)))
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(token) = self.closed_token {
            let _ = self.item.RemoveClosed(token);
        }
        if let Some(token) = self.token {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[derive(Default)]
struct Arrival {
    closed: std::sync::atomic::AtomicBool,
    pending: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
}
impl Arrival {
    fn close(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        self.signal();
    }
    fn signal(&self) {
        if let Ok(mut pending) = self.pending.lock() {
            *pending = true;
            self.wake.notify_one();
        }
    }
    fn wait(&self, timeout: std::time::Duration) {
        if let Ok(pending) = self.pending.lock() {
            if let Ok((mut pending, _)) = self.wake.wait_timeout_while(pending, timeout, |p| !*p) {
                *pending = false;
            }
        }
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn invalid_monitor_capture_never_opens_a_user_desktop_stream() {
        use windows::Win32::Graphics::{
            Direct3D::D3D_DRIVER_TYPE_WARP, Direct3D11::*, Gdi::HMONITOR,
        };
        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None::<&windows::Win32::Graphics::Dxgi::IDXGIAdapter>,
                D3D_DRIVER_TYPE_WARP,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
        }
        let device = device.unwrap();
        for monitor in [HMONITOR::default(), HMONITOR(usize::MAX as *mut _)] {
            let error = super::Capture::open(&device, monitor).err().unwrap();
            assert_eq!(error.to_string(), "invalid monitor handle");
        }
    }
    #[test]
    fn frame_notifications_are_latched_and_coalesce_without_a_frame_queue() {
        use super::Arrival;
        use std::time::Duration;
        let arrival = Arrival::default();
        assert!(!arrival.closed.load(std::sync::atomic::Ordering::Acquire));
        arrival.signal();
        arrival.signal();
        assert!(*arrival.pending.lock().unwrap());
        arrival.wait(Duration::ZERO);
        assert!(!*arrival.pending.lock().unwrap());
        arrival.wait(Duration::ZERO);
        assert!(!*arrival.pending.lock().unwrap());
        arrival.signal();
        arrival.wait(Duration::ZERO);
        assert!(!*arrival.pending.lock().unwrap());
        arrival.close();
        assert!(*arrival.pending.lock().unwrap());
        arrival.wait(Duration::ZERO);
        assert!(arrival.closed.load(std::sync::atomic::Ordering::Acquire));
    }
}
