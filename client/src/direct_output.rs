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
    IntelExternal {
        _slot: std::rc::Rc<()>,
    },
    Intel {
        _frame: crate::vpl_decode::Lease,
    },
    Amd {
        _surface: crate::amf_decode::Owned<evoparseq_native_decode_sys::amf::AMFSurface>,
    },
}
struct Slot<T, B, L> {
    resource: T,
    buffer: B,
    sample: Option<L>,
}
pub struct Presenter {
    manager: IPresentationManager,
    surface: IPresentationSurface,
    composition: IDCompositionDesktopDevice,
    target: IDCompositionTarget,
    _visual: IDCompositionVisual2,
    _content: IUnknown,
    _handle: OwnedHandle,
    buffers: Vec<Slot<ID3D11Texture2D, IPresentationBuffer, Lease>>,
}
// Query once per presenter. A successful format query is not proof that the
// decoder allocator supplied a displayable texture.
pub(crate) fn displayable_format(device: &ID3D11Device, format: DXGI_FORMAT) -> Option<bool> {
    let mut support = D3D11_FEATURE_DATA_FORMAT_SUPPORT2 {
        InFormat: format,
        ..Default::default()
    };
    // SAFETY: the feature, structure and length match and the call is synchronous.
    unsafe {
        device
            .CheckFeatureSupport(
                D3D11_FEATURE_FORMAT_SUPPORT2,
                std::ptr::from_mut(&mut support).cast(),
                std::mem::size_of_val(&support) as u32,
            )
            .ok()?;
    }
    Some(support.OutFormatSupport2 & D3D11_FORMAT_SUPPORT2_DISPLAYABLE.0 as u32 != 0)
}
impl Presenter {
    pub fn new(device: &ID3D11Device, hwnd: HWND) -> Result<Self> {
        // SAFETY: live device, texture and HWND on the owning video thread.
        unsafe {
            // Resolve only the Windows 11 entry point dynamically. Older systems
            // must still start and use the unchanged DXGI renderer.
            // Calling the linked composition API loads dcomp before symbol lookup.
            if crate::event_log::enabled() {
                crate::event_log::record(
                    "INFO",
                    "zero_copy_capabilities",
                    serde_json::json!({
                        "nv12_displayable":displayable_format(device,DXGI_FORMAT_NV12),
                        "p010_displayable":displayable_format(device,DXGI_FORMAT_P010)
                    }),
                );
            }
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

    // Check actual DComp acceptance while the original compressed IDR is
    // still available for the other direct backend. Reuse this registration.
    pub(crate) fn register_target(&mut self, texture: &ID3D11Texture2D) -> Result<()> {
        // SAFETY: this is a live texture owned by the session on the presenter device.
        let buffer = unsafe { self.manager.AddBufferFromResource(texture)? };
        self.buffers.push(Slot {
            resource: texture.clone(),
            buffer,
            sample: None,
        });
        Ok(())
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
            let Some(slot) = reserve(
                &mut self.buffers,
                texture,
                |buffer| Ok(buffer.IsAvailable()? != 0),
                |t| Ok(self.manager.AddBufferFromResource(t)?),
            )?
            else {
                return Ok(false);
            };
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

fn reserve<'a, T: PartialEq + Clone, B, L>(
    slots: &'a mut Vec<Slot<T, B, L>>,
    texture: &T,
    mut available: impl FnMut(&B) -> Result<bool>,
    register: impl FnOnce(&T) -> Result<B>,
) -> Result<Option<&'a mut Slot<T, B, L>>> {
    let mut held = 0;
    for slot in slots.iter_mut() {
        if slot.sample.is_some() {
            if available(&slot.buffer)? {
                slot.sample = None;
            } else {
                held += 1;
            }
        }
    }
    if held >= 2 {
        return Ok(None);
    }
    if let Some(i) = slots.iter().position(|v| &v.resource == texture) {
        let s = &mut slots[i];
        return Ok(if s.sample.is_none() { Some(s) } else { None });
    }
    ensure!(slots.len() < 31, "decoder pool changed");
    slots.push(Slot {
        resource: texture.clone(),
        buffer: register(texture)?,
        sample: None,
    });
    Ok(slots.last_mut())
}

pub(crate) fn submit_surface(
    desc: &D3D11_TEXTURE2D_DESC,
    index: u32,
    hdr: bool,
    matrix: Option<u32>,
    range: Option<u32>,
    size: (u32, u32),
    submit: impl FnOnce(DXGI_COLOR_SPACE_TYPE) -> Result<bool>,
) -> Result<bool> {
    let space = color_space(desc, index, hdr, matrix, range);
    let result = match space {
        Some(s) if size.0 > 0 && size.1 > 0 => submit(s),
        Some(_) => Ok(false),
        None => Err(anyhow::anyhow!(
            "decoder texture cannot be displayed directly"
        )),
    };
    result.inspect_err(|error| {
        log::warn!("direct presentation failed: {error}");
        crate::event_log::record(
            "INFO",
            "native_direct_rejected",
            serde_json::json!({
                "flags":desc.MiscFlags,"bind":desc.BindFlags,"displayable":space.is_some(),
                "format":desc.Format.0,"array_size":desc.ArraySize,"subresource":index,
                "shared_displayable":desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0 as u32 != 0
            }),
        );
    })
}
pub(crate) fn record_decode(
    s: &mut crate::video_output::Snapshot,
    size: (u32, u32),
    ten: bool,
    elapsed: std::time::Duration,
) {
    s.frames_decoded += 1;
    s.gpu_surface_output = true;
    s.d3d11_decoder_surface = Some(true);
    s.width = Some(size.0);
    s.height = Some(size.1);
    s.decoded_bit_depth = Some(if ten { 10 } else { 8 });
    s.decoded_chroma = Some("4:2:0");
    s.local_timing.decoder_residence.record(elapsed);
}
pub(crate) fn record_present(s: &mut crate::video_output::Snapshot, shown: bool, ten: bool) {
    if !shown {
        s.presentations_busy += 1;
        return;
    }
    s.frames_presented += 1;
    if s.vrr == crate::video_output::Vrr::SystemManaged {
        let now = std::time::Instant::now();
        if let Some(previous) = s.last_direct_submit.replace(now) {
            let interval = now.duration_since(previous);
            s.record_present_gap(
                interval,
                interval >= std::time::Duration::from_millis(25)
                    && evoparseq_core::diagnostics::active_relay_refreshes() > 0,
            );
        }
    }
    let label = if ten {
        "Active · P010"
    } else {
        "Active · NV12"
    };
    s.renderer = Some("Original decoder surface");
    s.presentation_mode = Some("Windows Presentation API");
    if s.zero_copy_status.as_deref() != Some(label) {
        s.zero_copy_status = Some(label.into());
    }
}

#[test]
fn original_surfaces_measure_only_successful_submissions() {
    let mut s = crate::video_output::Snapshot {
        vrr: crate::video_output::Vrr::SystemManaged,
        ..Default::default()
    };
    record_present(&mut s, true, false);
    let first = s.last_direct_submit;
    record_present(&mut s, false, false);
    assert_eq!(s.last_direct_submit, first);
    record_present(&mut s, true, true);
    assert_eq!(s.local_timing.present_interval.count, 1);
    assert_eq!(s.vrr.label(), "System managed");
}

#[test]
fn leases_are_retained_until_available_and_registration_is_bounded() {
    use std::rc::Rc;
    let lease = Rc::new(());
    let mut pool = Vec::new();
    for i in [0, 1] {
        reserve(&mut pool, &i, |_| Ok(false), |t| Ok(*t))
            .unwrap()
            .unwrap()
            .sample = Some(lease.clone());
        assert!(reserve(&mut pool, &i, |_| Ok(false), |_| panic!())
            .unwrap()
            .is_none());
    }
    assert_eq!(Rc::strong_count(&lease), 3);
    assert!(reserve(&mut pool, &2, |_| Ok(false), |_| panic!())
        .unwrap()
        .is_none());
    assert!(reserve(
        &mut pool,
        &0,
        |_| anyhow::bail!("device lost"),
        |_| panic!()
    )
    .is_err());
    let slot = reserve(&mut pool, &0, |id| Ok(*id == 0), |_| panic!())
        .unwrap()
        .unwrap();
    assert_eq!(slot.resource, 0);
    assert_eq!(Rc::strong_count(&lease), 2);
    assert!(reserve(
        &mut pool,
        &2,
        |_| Ok(true),
        |_| anyhow::bail!("registration failed")
    )
    .is_err());
    assert_eq!(pool.len(), 2);
    assert_eq!(Rc::strong_count(&lease), 1);
    for id in 2..31 {
        assert!(reserve(&mut pool, &id, |_| panic!(), |v| Ok(*v))
            .unwrap()
            .is_some());
    }
    assert!(reserve(&mut pool, &31, |_| panic!(), |_| panic!()).is_err());
    assert!(reserve(&mut pool, &30, |_| panic!(), |_| panic!())
        .unwrap()
        .is_some());
}
#[test]
fn direct_stats_require_a_successful_present() {
    let mut s = crate::video_output::Snapshot::default();
    let mut t = D3D11_TEXTURE2D_DESC {
        Format: DXGI_FORMAT_NV12,
        ArraySize: 1,
        MipLevels: 1,
        BindFlags: D3D11_BIND_DECODER.0 as u32,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0 as u32,
        ..Default::default()
    };
    t.SampleDesc.Count = 1;
    let size = (1920, 1080);
    for ten in [false, true] {
        t.Format = if ten {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };
        for shown in [false, true, true] {
            let before = s.frames_presented;
            record_decode(&mut s, size, ten, std::time::Duration::from_millis(1));
            let actual = submit_surface(&t, 0, ten, None, None, size, |_| Ok(shown)).unwrap();
            s.renderer = None;
            s.presentation_mode = None;
            record_present(&mut s, actual, ten);
            assert_eq!(s.renderer, shown.then_some("Original decoder surface"));
            assert_eq!(
                s.presentation_mode,
                shown.then_some("Windows Presentation API")
            );
            assert_eq!(s.frames_presented, before + u64::from(shown));
            if before == 0 && !shown {
                assert!(s.zero_copy_status.is_none());
            }
            if shown {
                assert_eq!(
                    s.zero_copy_status.as_deref(),
                    Some(if ten {
                        "Active · P010"
                    } else {
                        "Active · NV12"
                    })
                );
            }
        }
        assert!(!submit_surface(&t, 0, ten, None, None, (0, 1), |_| panic!()).unwrap());
        assert!(submit_surface(&t, 1, ten, None, None, size, |_| panic!()).is_err());
        assert!(submit_surface(&t, 0, ten, None, None, size, |_| anyhow::bail!("lost")).is_err());
    }
    assert_eq!(s.frames_decoded, 6);
    assert_eq!(s.presentations_busy, 2);
    assert_eq!(s.decoded_bit_depth, Some(10));
    assert_eq!((s.width, s.height), (Some(1920), Some(1080)));
}
