//! oneVPL external decode targets. The session owns one immutable allocation;
//! the presenter holds a separate lease until Windows releases each buffer.
use super::*;
use std::{cell::UnsafeCell, rc::Rc};
use windows::Win32::Graphics::Dxgi::Common::*;

type Query =
    unsafe extern "C" fn(mfxSession, *mut mfxVideoParam, *mut mfxFrameAllocRequest) -> mfxStatus;
type Register = unsafe extern "C" fn(mfxSession, *mut mfxFrameAllocator) -> mfxStatus;
type Sync = unsafe extern "C" fn(mfxSession, mfxSyncPoint, u32) -> mfxStatus;

fn descriptor(req: &mfxFrameAllocRequest) -> Result<D3D11_TEXTURE2D_DESC> {
    let flags = i32::from(req.Type);
    let required = MFX_MEMTYPE_VIDEO_MEMORY_DECODER_TARGET
        | MFX_MEMTYPE_FROM_DECODE
        | MFX_MEMTYPE_EXTERNAL_FRAME;
    ensure!(
        flags & required == required && flags & MFX_MEMTYPE_SYSTEM_MEMORY == 0,
        "not external decoder memory"
    );
    ensure!(
        req.NumFrameMin > 0 && (req.NumFrameMin..=29).contains(&req.NumFrameSuggested),
        "invalid pool size"
    );
    let size = unsafe { req.Info.__bindgen_anon_1.__bindgen_anon_1 };
    ensure!(
        [size.Width, size.Height]
            .into_iter()
            .all(|n| (2..=8192).contains(&n) && n % 2 == 0),
        "invalid surface dimensions"
    );
    let format = match req.Info.FourCC {
        n if n == MFX_FOURCC_NV12 as u32 => DXGI_FORMAT_NV12,
        n if n == MFX_FOURCC_P010 as u32 => DXGI_FORMAT_P010,
        _ => anyhow::bail!("unsupported decoder target"),
    };
    // Cap aggregate texture storage before allocating anything for an untrusted header.
    let bytes =
        u64::from(size.Width) * u64::from(size.Height) * u64::from(req.NumFrameSuggested + 2) * 3;
    let bytes = if format == DXGI_FORMAT_NV12 {
        bytes / 2
    } else {
        bytes
    };
    ensure!(bytes <= 512 * 1024 * 1024, "oversized direct pool");
    Ok(D3D11_TEXTURE2D_DESC {
        Width: size.Width.into(),
        Height: size.Height.into(),
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_DECODER.0 as u32,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED
            | D3D11_RESOURCE_MISC_SHARED_NTHANDLE
            | D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE)
            .0 as u32,
        ..Default::default()
    })
}

struct Allocation {
    desc: D3D11_TEXTURE2D_DESC,
    ids: Box<[mfxMemId]>,
    active: std::sync::atomic::AtomicBool,
}
// The callback table and pthis allocation remain at stable addresses until MFXClose.
// No Rust reference to a working mfxFrameSurface1 crosses an SDK call.
unsafe extern "C" fn alloc(
    this: mfxHDL,
    req: *mut mfxFrameAllocRequest,
    out: *mut mfxFrameAllocResponse,
) -> mfxStatus {
    let (Some(pool), Some(req), false) = (
        this.cast::<Allocation>().as_ref(),
        req.as_ref(),
        out.is_null(),
    ) else {
        return MFX_ERR_NULL_PTR;
    };
    let Ok(d) = descriptor(req) else {
        return MFX_ERR_UNSUPPORTED;
    };
    if (d.Width, d.Height, d.Format) != (pool.desc.Width, pool.desc.Height, pool.desc.Format)
        || usize::from(req.NumFrameSuggested) > pool.ids.len()
        || pool.active.swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        return MFX_ERR_UNSUPPORTED;
    }
    out.write(mfxFrameAllocResponse {
        AllocId: req.__bindgen_anon_1.AllocId,
        mids: pool.ids.as_ptr().cast_mut(),
        NumFrameActual: pool.ids.len() as u16,
        ..Default::default()
    });
    MFX_ERR_NONE
}
unsafe extern "C" fn free(this: mfxHDL, out: *mut mfxFrameAllocResponse) -> mfxStatus {
    let (Some(pool), Some(out)) = (this.cast::<Allocation>().as_ref(), out.as_mut()) else {
        return MFX_ERR_NULL_PTR;
    };
    if !std::ptr::eq(out.mids, pool.ids.as_ptr())
        || !pool.active.swap(false, std::sync::atomic::Ordering::AcqRel)
    {
        return MFX_ERR_INVALID_HANDLE;
    }
    out.mids = null_mut();
    out.NumFrameActual = 0;
    MFX_ERR_NONE
}
unsafe extern "C" fn handle(this: mfxHDL, id: mfxMemId, out: *mut mfxHDL) -> mfxStatus {
    let Some(pool) = this.cast::<Allocation>().as_ref() else {
        return MFX_ERR_NULL_PTR;
    };
    if out.is_null() || !pool.ids.contains(&id) {
        return MFX_ERR_INVALID_HANDLE;
    }
    // Borrowed ID3D11Texture2D and subresource zero, per the D3D11 allocator ABI.
    out.cast::<mfxHDLPair>().write(mfxHDLPair {
        first: id,
        second: null_mut(),
    });
    MFX_ERR_NONE
}
unsafe extern "C" fn no_map(_: mfxHDL, _: mfxMemId, _: *mut mfxFrameData) -> mfxStatus {
    MFX_ERR_UNSUPPORTED
}

impl Allocation {
    fn callbacks(&self) -> mfxFrameAllocator {
        mfxFrameAllocator {
            pthis: std::ptr::from_ref(self).cast_mut().cast(),
            Alloc: Some(alloc),
            Free: Some(free),
            GetHDL: Some(handle),
            Lock: Some(no_map),
            Unlock: Some(no_map),
            ..Default::default()
        }
    }
}
struct Work {
    frames: Box<[UnsafeCell<mfxFrameSurface1>]>,
    leases: Vec<Rc<()>>,
}
impl Work {
    fn new(info: mfxFrameInfo, ids: &[mfxMemId]) -> Self {
        let frames = ids
            .iter()
            .map(|&id| {
                let mut f = mfxFrameSurface1 {
                    Info: info,
                    ..Default::default()
                };
                f.Data.MemId = id;
                UnsafeCell::new(f)
            })
            .collect();
        Self {
            frames,
            leases: ids.iter().map(|_| Rc::new(())).collect(),
        }
    }
    fn available(&self) -> Result<*mut mfxFrameSurface1> {
        let index = self
            .frames
            .iter()
            .zip(&self.leases)
            // The serial decode worker checks Locked between synchronized calls.
            .position(|(f, l)| unsafe { (*f.get()).Data.Locked } == 0 && Rc::strong_count(l) == 1)
            .context("no available direct target")?;
        Ok(self.frames[index].get())
    }
    fn index(&self, frame: *mut mfxFrameSurface1) -> Result<usize> {
        self.frames
            .iter()
            .position(|f| std::ptr::eq(f.get(), frame))
            .context("unknown decoder output")
    }
}
pub(super) struct Pool {
    allocation: Box<Allocation>,
    callbacks: Box<mfxFrameAllocator>,
    work: Work,
    pub(super) textures: Vec<ID3D11Texture2D>,
    sync: Sync,
}
impl Pool {
    pub(super) unsafe fn install(
        decoder: &mut Decoder,
        device: &ID3D11Device,
        p: &mut mfxVideoParam,
    ) -> Result<()> {
        let lib = decoder
            .api
            ._library
            .as_ref()
            .context("missing dispatcher")?;
        let query = *lib.get::<Query>(b"MFXVideoDECODE_QueryIOSurf\0")?;
        let register = *lib.get::<Register>(b"MFXVideoCORE_SetFrameAllocator\0")?;
        let sync = *lib.get::<Sync>(b"MFXVideoCORE_SyncOperation\0")?;
        let mut req = mfxFrameAllocRequest::default();
        check(query(decoder.session, p, &mut req), "query surfaces")?;
        let desc = descriptor(&req)?;
        ensure!(
            crate::direct_output::displayable_format(device, desc.Format) != Some(false),
            "unsupported display format"
        );
        let pool = decoder
            .external
            .insert(Self::create(device, desc, &req, sync)?);
        check(
            register(decoder.session, &mut *pool.callbacks),
            "register direct surfaces",
        )
    }
    unsafe fn create(
        device: &ID3D11Device,
        desc: D3D11_TEXTURE2D_DESC,
        req: &mfxFrameAllocRequest,
        sync: Sync,
    ) -> Result<Self> {
        let mut textures = Vec::new();
        // One displayed and one retiring target can remain owned by the compositor.
        // This is surface lifetime headroom, not a decoded-picture queue.
        for _ in 0..req.NumFrameSuggested + 2 {
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            textures.push(texture.context("missing texture")?);
        }
        let ids = textures.iter().map(|t| t.as_raw()).collect();
        let allocation = Box::new(Allocation {
            desc,
            ids,
            active: Default::default(),
        });
        let work = Work::new(req.Info, &allocation.ids);
        let callbacks = Box::new(allocation.callbacks());
        Ok(Self {
            allocation,
            callbacks,
            work,
            textures,
            sync,
        })
    }
    pub(super) fn work(&self) -> Result<*mut mfxFrameSurface1> {
        self.work.available()
    }
    pub(super) unsafe fn finish(
        &self,
        session: mfxSession,
        frame: *mut mfxFrameSurface1,
        sync: mfxSyncPoint,
    ) -> Result<(&ID3D11Texture2D, crate::direct_output::Lease)> {
        ensure!(!sync.is_null(), "no external sync point");
        check((self.sync)(session, sync, 2000), "sync direct surface")?;
        let i = self.work.index(frame)?;
        ensure!(
            (*frame).Data.MemId == self.allocation.ids[i],
            "mismatched target"
        );
        Ok((
            &self.textures[i],
            crate::direct_output::Lease::IntelExternal {
                _slot: self.work.leases[i].clone(),
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> mfxFrameAllocRequest {
        let mut r = mfxFrameAllocRequest {
            Type: (MFX_MEMTYPE_VIDEO_MEMORY_DECODER_TARGET
                | MFX_MEMTYPE_EXTERNAL_FRAME
                | MFX_MEMTYPE_FROM_DECODE) as u16,
            NumFrameMin: 2,
            NumFrameSuggested: 3,
            ..Default::default()
        };
        r.Info.FourCC = MFX_FOURCC_NV12 as u32;
        r.Info.__bindgen_anon_1.__bindgen_anon_1.Width = 1920;
        r.Info.__bindgen_anon_1.__bindgen_anon_1.Height = 1088;
        r
    }
    #[test]
    fn only_displayable_individual_video_memory_targets() {
        let mut r = request();
        let d = descriptor(&r).unwrap();
        assert_eq!(
            (d.Width, d.Height, d.ArraySize, d.Format),
            (1920, 1088, 1, DXGI_FORMAT_NV12)
        );
        assert_eq!(d.CPUAccessFlags, 0);
        assert_eq!(d.BindFlags, D3D11_BIND_DECODER.0 as u32);
        assert_ne!(
            d.MiscFlags & D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0 as u32,
            0
        );
        r.Info.FourCC = MFX_FOURCC_P010 as u32;
        assert_eq!(descriptor(&r).unwrap().Format, DXGI_FORMAT_P010);
        r.Info.FourCC = 0;
        assert!(descriptor(&r).is_err());
        let mut huge = request();
        huge.NumFrameSuggested = 29;
        huge.Info.__bindgen_anon_1.__bindgen_anon_1.Width = 8192;
        huge.Info.__bindgen_anon_1.__bindgen_anon_1.Height = 8192;
        assert!(descriptor(&huge).is_err());
        for n in [0, 1, 30, u16::MAX] {
            let mut r = request();
            r.NumFrameSuggested = n;
            assert!(descriptor(&r).is_err());
        }
        let mut r = request();
        r.Type |= MFX_MEMTYPE_SYSTEM_MEMORY as u16;
        assert!(descriptor(&r).is_err());
        let mut r = request();
        r.Info.__bindgen_anon_1.__bindgen_anon_1.Width = 1919;
        assert!(descriptor(&r).is_err());
    }
    #[test]
    fn callbacks_validate_identity_size_and_lifetime() {
        let mut r = request();
        let mut markers = [0u32; 3];
        let pool = Allocation {
            desc: descriptor(&r).unwrap(),
            ids: markers
                .iter_mut()
                .map(|m| std::ptr::from_mut(m).cast())
                .collect(),
            active: Default::default(),
        };
        let callbacks = pool.callbacks();
        let ctx = callbacks.pthis;
        let mut out = mfxFrameAllocResponse::default();
        unsafe {
            let alloc = callbacks.Alloc.unwrap();
            assert_eq!(alloc(null_mut(), &mut r, &mut out), MFX_ERR_NULL_PTR);
            r.Type = 0;
            assert_eq!(alloc(ctx, &mut r, &mut out), MFX_ERR_UNSUPPORTED);
            r = request();
            r.NumFrameSuggested = 4;
            assert_eq!(alloc(ctx, &mut r, &mut out), MFX_ERR_UNSUPPORTED);
            r = request();
            assert_eq!(alloc(ctx, &mut r, &mut out), MFX_ERR_NONE);
            assert_eq!(out.NumFrameActual, 3);
            assert_eq!(alloc(ctx, &mut r, &mut out), MFX_ERR_UNSUPPORTED);
            let mut pair = mfxHDLPair::default();
            let ptr = std::ptr::from_mut(&mut pair).cast();
            let get = callbacks.GetHDL.unwrap();
            assert_eq!(get(null_mut(), pool.ids[0], ptr), MFX_ERR_NULL_PTR);
            assert_eq!(get(ctx, null_mut(), ptr), MFX_ERR_INVALID_HANDLE);
            assert_eq!(get(ctx, pool.ids[1], ptr), MFX_ERR_NONE);
            assert_eq!(pair.first, pool.ids[1]);
            assert!(pair.second.is_null());
            assert_eq!(
                callbacks.Lock.unwrap()(ctx, pool.ids[0], null_mut()),
                MFX_ERR_UNSUPPORTED
            );
            let free = callbacks.Free.unwrap();
            assert_eq!(free(ctx, null_mut()), MFX_ERR_NULL_PTR);
            assert_eq!(free(ctx, &mut out), MFX_ERR_NONE);
            assert!(out.mids.is_null());
            assert_eq!(free(ctx, &mut out), MFX_ERR_INVALID_HANDLE);
        }
    }
    fn warp() -> Result<ID3D11Device> {
        use windows::Win32::{Foundation::HMODULE, Graphics::Direct3D::D3D_DRIVER_TYPE_WARP};
        // WARP supplies actual COM lifetimes, without pretending to support hardware decode.
        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            device.context("WARP device")
        }
    }
    unsafe fn test_pool(device: &ID3D11Device) -> Result<Pool> {
        unsafe extern "C" fn done(_: mfxSession, _: mfxSyncPoint, _: u32) -> mfxStatus {
            MFX_ERR_NONE
        }
        let req = request();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 16,
            Height: 16,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            MiscFlags: 0,
            ..descriptor(&req)?
        };
        Pool::create(device, desc, &req, done)
    }
    #[test]
    fn unavailable_allocator_preserves_startup_sample_and_never_submits() -> Result<()> {
        let device = warp()?;
        let mut decoder = super::super::tests::fixture(Codec::Av1);
        let idr = [0x12, 0, 0x0a, 1, 1];
        unsafe {
            assert!(decoder.prepare_direct(&device, &[]).is_err());
            let err = decoder.prepare_direct(&device, &idr).unwrap_err();
            assert!(err.to_string().contains("missing dispatcher"));
        }
        assert_eq!(idr, [0x12, 0, 0x0a, 1, 1]);
        assert!(!decoder.initialized);
        assert!(decoder.direct_target().is_none());
        assert_eq!(decoder.pending_pictures, 0);
        Ok(())
    }
    #[test]
    fn external_decode_delivers_the_original_target_and_rejects_offset_crops() -> Result<()> {
        unsafe extern "C" fn output(
            _: mfxSession,
            _: *mut mfxBitstream,
            work: *mut mfxFrameSurface1,
            frame: *mut *mut mfxFrameSurface1,
            sync: *mut mfxSyncPoint,
        ) -> mfxStatus {
            if work.is_null() {
                return MFX_ERR_NULL_PTR;
            }
            *frame = work;
            *sync = std::ptr::dangling_mut();
            MFX_ERR_NONE
        }
        let device = warp()?;
        let mut decoder = super::super::tests::fixture(Codec::H264);
        decoder.api.decode = output;
        decoder.initialized = true;
        unsafe {
            decoder.external = Some(test_pool(&device)?);
            let original = decoder.direct_target().unwrap().as_raw();
            let work = decoder.external.as_ref().unwrap().work()?;
            (*work).Info.__bindgen_anon_1.__bindgen_anon_1.CropW = 16;
            (*work).Info.__bindgen_anon_1.__bindgen_anon_1.CropH = 16;
            let mut received = None;
            decoder.decode(&[1; 64], |texture, w, h, lease| {
                assert_eq!((texture.as_raw(), w, h), (original, 16, 16));
                received = Some(lease);
                Ok(())
            })?;
            assert!(received.is_some());
            assert_ne!(decoder.external.as_ref().unwrap().work()?, work);
            drop(received);
            (*work).Info.__bindgen_anon_1.__bindgen_anon_1.CropX = 1;
            let e = decoder
                .decode(&[2; 64], |_, _, _, _| {
                    panic!("offset crop must not be submitted")
                })
                .unwrap_err();
            assert!(e.to_string().contains("crop origin"));
        }
        Ok(())
    }
    #[test]
    fn submitted_texture_is_leased_until_presenter_release() -> Result<()> {
        let device = warp()?;
        unsafe {
            let pool = test_pool(&device)?;
            let first = pool.work()?;
            assert!(pool.finish(null_mut(), first, null_mut()).is_err());
            let sync = std::ptr::dangling_mut();
            let (texture, lease) = pool.finish(null_mut(), first, sync)?;
            assert_eq!(texture.as_raw(), pool.allocation.ids[0]);
            assert_ne!(pool.work()?, first);
            drop(lease);
            assert_eq!(pool.work()?, first);
            (*first).Data.MemId = null_mut();
            assert!(pool.finish(null_mut(), first, sync).is_err());
        }
        Ok(())
    }
    #[test]
    fn decoder_locks_and_compositor_leases_are_independent() {
        let mut markers = [0u32; 2];
        let ids: Vec<mfxMemId> = markers
            .iter_mut()
            .map(|m| std::ptr::from_mut(m).cast())
            .collect();
        let mut work = Work::new(request().Info, &ids);
        let first = work.available().unwrap();
        assert_eq!(work.index(first).unwrap(), 0);
        let displayed = work.leases[0].clone();
        let second = work.available().unwrap();
        assert_eq!(work.index(second).unwrap(), 1);
        assert!(work.index(null_mut()).is_err());
        work.frames[1].get_mut().Data.Locked = 1;
        assert!(work.available().is_err());
        drop(displayed);
        assert_eq!(work.available().unwrap(), first);
    }
}
