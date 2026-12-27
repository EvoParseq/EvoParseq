//! Direct presentation on the decoder worker. The sample itself keeps the pool slot leased.
use anyhow::{ensure, Context, Result};
use std::ffi::c_void;
use windows::{
    core::{s, w, IUnknown, Interface, GUID, HRESULT},
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, RECT},
        Graphics::{
            CompositionSwapchain::*,
            Direct3D11::*,
            DirectComposition::*,
            Dxgi::{Common::*, IDXGIDevice},
        },
        Media::MediaFoundation::IMFSample,
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
    },
};
struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// The presenter is the first field of the decoder session, so every retained
// vendor lease is released on the same thread before the decoder is dropped.
pub(crate) enum Lease {
    Media {
        _sample: IMFSample,
    },
    Intel {
        _frame: crate::vpl_decode::Lease,
    },
    Amd {
        _surface: crate::amf_decode::Owned<evoparseq_native_decode_sys::amf::AMFSurface>,
    },
}
struct Slot {
    resource: ID3D11Texture2D,
    buffer: IPresentationBuffer,
    sample: Option<Lease>,
}
pub struct Presenter {
    manager: IPresentationManager,
    surface: IPresentationSurface,
    composition: IDCompositionDesktopDevice,
    target: IDCompositionTarget,
    _visual: IDCompositionVisual2,
    _content: IUnknown,
    _handle: OwnedHandle,
    buffers: Vec<Slot>,
}
impl Presenter {
    pub fn new(device: &ID3D11Device, hwnd: HWND) -> Result<Self> {
        // SAFETY: live device, texture and HWND on the owning video thread.
        unsafe {
            // Resolve only the Windows 11 entry point dynamically. Older systems
            // must still start and use the unchanged DXGI renderer.
            // Calling the linked composition API loads dcomp before symbol lookup.
            let dxgi: IDXGIDevice = device.cast()?;
            let composition: IDCompositionDesktopDevice = DCompositionCreateDevice2(&dxgi)?;
            let module = GetModuleHandleW(w!("dcomp.dll"))?;
            let symbol = GetProcAddress(module, s!("CreatePresentationFactory"))
                .context("Windows Presentation API unavailable")?;
            type Create =
                unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
            let create: Create = std::mem::transmute(symbol);
            let mut raw = std::ptr::null_mut();
            create(device.as_raw(), &IPresentationFactory::IID, &mut raw).ok()?;
            let factory = IPresentationFactory::from_raw(raw);
            ensure!(
                factory.IsPresentationSupported() != 0,
                "direct presentation unsupported"
            );
            let manager = factory.CreatePresentationManager()?;
            let handle = OwnedHandle(DCompositionCreateSurfaceHandle(0x001f0003, None)?);
            let surface = manager.CreatePresentationSurface(handle.0)?;
            surface.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE)?;

            let target = composition.CreateTargetForHwnd(hwnd, true)?;
            let visual = composition.CreateVisual()?;
            let content = composition.CreateSurfaceFromHandle(handle.0)?;
            visual.SetContent(&content)?;
            target.SetRoot(&visual)?;
            composition.Commit()?;
            Ok(Self {
                manager,
                surface,
                composition,
                target,
                _visual: visual,
                _content: content,
                _handle: handle,
                buffers: Vec::new(),
            })
        }
    }

    pub fn submit(
        &mut self,
        sample: Lease,
        texture: &ID3D11Texture2D,
        source: RECT,
        client: (u32, u32),
        space: DXGI_COLOR_SPACE_TYPE,
    ) -> Result<bool> {
        let (target, transform) = layout(source, client)?;
        // SAFETY: all objects live on the decoder worker. Never wait on the compositor.
        unsafe {
            let mut held = 0;
            for slot in &mut self.buffers {
                if slot.sample.is_some() {
                    if slot.buffer.IsAvailable()? != 0 {
                        slot.sample = None;
                    } else {
                        held += 1;
                    }
                }
            }
            if held >= 2 {
                return Ok(false);
            }
            let slot = if let Some(index) = self.buffers.iter().position(|v| &v.resource == texture)
            {
                &mut self.buffers[index]
            } else {
                ensure!(self.buffers.len() < 31, "decoder pool changed");
                self.buffers.push(Slot {
                    resource: texture.clone(),
                    buffer: self.manager.AddBufferFromResource(texture)?,
                    sample: None,
                });
                self.buffers.last_mut().unwrap()
            };
            if slot.sample.is_some() {
                return Ok(false);
            }
            self.surface.SetSourceRect(&source)?;
            self.surface.SetColorSpace(space)?;
            self.surface.SetLetterboxingMargins(
                target[0] as f32,
                target[1] as f32,
                (client.0 as i32 - target[2]) as f32,
                (client.1 as i32 - target[3]) as f32,
            )?;
            self.surface.SetTransform(&transform)?;
            self.surface.SetBuffer(&slot.buffer)?;
            // Immediate readiness, no target-time pacing and no CPU completion wait.
            self.manager
                .SetTargetTime(SystemInterruptTime { value: 0 })?;

            self.manager.Present()?;
            slot.sample = Some(sample);
            Ok(true)
        }
    }
}
impl Drop for Presenter {
    fn drop(&mut self) {
        unsafe {
            let _ = self.target.SetRoot(None);
            let _ = self.composition.Commit();
            // Detaching the visual is sufficient. Never submit a new GPU
            // present from Drop, especially before any buffer was registered
            // or after a decoder/device failure. Presentation keeps outstanding
            // buffer references alive until they can safely be retired.
        }
    }
}

pub fn color_space(
    t: &D3D11_TEXTURE2D_DESC,
    index: u32,
    hdr: bool,
    matrix: Option<u32>,
    range: Option<u32>,
) -> Option<DXGI_COLOR_SPACE_TYPE> {
    if index != 0
        || t.ArraySize != 1
        || t.MipLevels != 1
        || t.SampleDesc.Count != 1
        || t.CPUAccessFlags != 0
        || t.BindFlags & D3D11_BIND_DECODER.0 as u32 == 0
        || t.MiscFlags & D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0 as u32 == 0
        || !matches!(t.Format, DXGI_FORMAT_NV12 | DXGI_FORMAT_P010)
    {
        return None;
    }
    match (hdr, matrix, range) {
        (true, None | Some(4), None | Some(2)) if t.Format == DXGI_FORMAT_P010 => {
            Some(DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020)
        }
        (false, None | Some(1), None | Some(2)) => {
            Some(DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709)
        }
        (false, None | Some(1), Some(1)) => Some(DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709),
        (false, Some(2), None | Some(2)) => Some(DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601),
        (false, Some(2), Some(1)) => Some(DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601),
        _ => None,
    }
}

#[test]
fn accept_only_individual_displayable_decoder_surfaces() {
    let mut t = D3D11_TEXTURE2D_DESC {
        Format: DXGI_FORMAT_NV12,
        ArraySize: 1,
        MipLevels: 1,
        BindFlags: D3D11_BIND_DECODER.0 as u32,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0 as u32,
        ..Default::default()
    };
    t.SampleDesc.Count = 1;
    for (matrix, limited, full) in [
        (
            1,
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
        ),
        (
            2,
            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
        ),
    ] {
        assert_eq!(color_space(&t, 0, false, Some(matrix), Some(1)), Some(full));
        assert_eq!(color_space(&t, 0, false, Some(matrix), None), Some(limited));
    }
    assert!(color_space(&t, 0, true, None, None).is_none());
    t.Format = DXGI_FORMAT_P010;
    assert_eq!(
        color_space(&t, 0, true, Some(4), Some(2)),
        Some(DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020)
    );
    assert!(color_space(&t, 1, false, None, None).is_none());
    t.ArraySize = 2;
    assert!(color_space(&t, 0, false, None, None).is_none());
    t.ArraySize = 1;
    t.MiscFlags = 0;
    assert!(color_space(&t, 0, false, None, None).is_none());
}

fn layout(source: RECT, client: (u32, u32)) -> Result<([i32; 4], PresentationTransform)> {
    ensure!(
        source.left >= 0
            && source.top >= 0
            && source.right > source.left
            && source.bottom > source.top,
        "invalid decoder crop"
    );
    let width = (source.right - source.left) as u32;
    let height = (source.bottom - source.top) as u32;
    let target = crate::viewport::Viewport {
        source: (width, height),
        client,
    }
    .rect()
    .context("empty viewport")?;
    Ok((
        target,
        PresentationTransform {
            M31: target[0] as f32,
            M32: target[1] as f32,
            M11: (target[2] - target[0]) as f32 / width as f32,
            M22: (target[3] - target[1]) as f32 / height as f32,
            ..Default::default()
        },
    ))
}
#[test]
fn crop_scaling_and_letterbox_match_the_client_pointer_viewport() {
    let rect = RECT {
        left: 8,
        top: 4,
        right: 1928,
        bottom: 1084,
    };
    for (client, expected) in [
        ((1920, 1200), [0, 60, 1920, 1140]),
        ((1600, 720), [160, 0, 1440, 720]),
        ((1920, 1080), [0, 0, 1920, 1080]),
    ] {
        let (r, t) = layout(rect, client).unwrap();
        assert_eq!(r, expected);
        assert_eq!(t.M31, r[0] as f32);
        assert_eq!(t.M32, r[1] as f32);
        assert!((t.M11 - t.M22).abs() < 0.0001);
    }
    assert!(layout(rect, (0, 0)).is_err());
    assert!(layout(RECT::default(), (1, 1)).is_err());
    assert!(layout(RECT { left: -1, ..rect }, (1, 1)).is_err());
}
