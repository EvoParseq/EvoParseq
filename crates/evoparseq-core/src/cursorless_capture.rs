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
            Gdi::HMONITOR,
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
            RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
        },
    },
};
struct Apartment(std::marker::PhantomData<std::rc::Rc<()>>);
impl Apartment {
    fn open() -> Result<Self> {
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
        if let Err(error) = session
            .SetIsCursorCaptureEnabled(false)
            .and_then(|_| session.StartCapture())
        {
            let _ = session.Close();
            let _ = pool.Close();
            return Err(error.into());
        }
        Ok(Self {
            session,
            pool,
            size,
            _apartment: apartment,
        })
    }
    pub fn next(&self) -> Result<Option<(Frame, ID3D11Texture2D)>> {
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
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
