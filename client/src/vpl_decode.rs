//! oneVPL hardware decode with internal or explicitly displayable D3D11 targets.
#[path = "vpl_pool.rs"]
mod pool;
use crate::video_stream::Codec;
use anyhow::{ensure, Context, Result};
use evoparseq_native_decode_sys::vpl::*;
use std::{ffi::c_void, ptr::null_mut};
use windows::{
    core::Interface,
    Win32::Graphics::{Direct3D11::*, Dxgi::*},
};
macro_rules! api {
    ($( $field:ident : $signature:ty => $name:literal ),+ $(,)?) => {
        struct Api { $( $field: $signature, )+ _library: Option<libloading::os::windows::Library> }
        impl Api {
            unsafe fn load() -> Result<Self> {
                let library = libloading::os::windows::Library::load_with_flags("libvpl.dll", 0x800)
                    .context("Intel oneVPL dispatcher libvpl.dll unavailable in System32; install the official Intel oneVPL dispatcher/runtime")?;
                Ok(Self { $( $field: *library.get::<$signature>(concat!($name, "\0").as_bytes())?, )+ _library: Some(library) })
            }
        }
    }
}
// Signatures match the pinned public mfxdispatcher.h, mfxsession.h/mfxvideo.h.
// MFX_CDECL is extern C, including Windows x64. No private runtime entry points.
api! {
    load: unsafe extern "C" fn() -> mfxLoader => "MFXLoad",
    unload: unsafe extern "C" fn(mfxLoader) -> () => "MFXUnload",
    config: unsafe extern "C" fn(mfxLoader) -> mfxConfig => "MFXCreateConfig",
    filter: unsafe extern "C" fn(mfxConfig, *const u8, mfxVariant) -> mfxStatus => "MFXSetConfigFilterProperty",
    create: unsafe extern "C" fn(mfxLoader, u32, *mut mfxSession) -> mfxStatus => "MFXCreateSession",
    close: unsafe extern "C" fn(mfxSession) -> mfxStatus => "MFXClose",

    header: unsafe extern "C" fn(mfxSession, *mut mfxBitstream, *mut mfxVideoParam) -> mfxStatus => "MFXVideoDECODE_DecodeHeader",
    query: unsafe extern "C" fn(mfxSession, *mut mfxVideoParam, *mut mfxVideoParam) -> mfxStatus => "MFXVideoDECODE_Query",
    init: unsafe extern "C" fn(mfxSession, *mut mfxVideoParam) -> mfxStatus => "MFXVideoDECODE_Init",
    decode: unsafe extern "C" fn(mfxSession, *mut mfxBitstream, *mut mfxFrameSurface1, *mut *mut mfxFrameSurface1, *mut mfxSyncPoint) -> mfxStatus => "MFXVideoDECODE_DecodeFrameAsync",
}
fn variant_u32(value: u32) -> mfxVariant {
    let mut result = mfxVariant {
        Version: mfxStructVersion { Version: 0x100 },
        Type: MFX_VARIANT_TYPE_U32,
        ..Default::default()
    };
    result.Data.U32 = value;
    result
}
fn variant_pointer(value: *mut c_void) -> mfxVariant {
    let mut result = mfxVariant {
        Version: mfxStructVersion { Version: 0x100 },
        Type: MFX_VARIANT_TYPE_PTR,
        ..Default::default()
    };
    result.Data.Ptr = value;
    result
}

#[repr(align(32))]
#[derive(Clone, Copy)]
struct Block {
    _bytes: [u8; 32],
}
pub(super) struct Decoder {
    api: Api,
    loader: mfxLoader,
    session: mfxSession,
    codec: Codec,
    initialized: bool,
    external: Option<pool::Pool>,
    pub(super) timings: Option<(std::time::Duration, std::time::Duration)>,
    pending_pictures: u8,
    damaged: u8,
    buffer: Vec<Block>,
    tiles: evoparseq_core::h264::TileInput,
    group_reported: bool,
}
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                (self.api.close)(self.session);
            }
            (self.api.unload)(self.loader);
        }
    }
}
pub(crate) struct Lease(
    *mut mfxFrameSurface1,
    unsafe extern "C" fn(*mut mfxFrameSurface1) -> mfxStatus,
);
impl Drop for Lease {
    fn drop(&mut self) {
        unsafe {
            (self.1)(self.0);
        }
    }
}
impl Decoder {
    pub(super) unsafe fn open(device: &ID3D11Device, codec: Codec) -> Result<Self> {
        let selected: IDXGIDevice = device.cast()?;
        let expected = selected.GetAdapter()?.GetDesc()?.AdapterLuid;
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut selected_index = None;
        for index in 0..64 {
            let adapter = match factory.EnumAdapters1(index) {
                Ok(adapter) => adapter,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error.into()),
            };
            let luid = adapter.GetDesc1()?.AdapterLuid;
            if luid.HighPart == expected.HighPart && luid.LowPart == expected.LowPart {
                selected_index = Some(index);
                break;
            }
        }
        let adapter_index =
            selected_index.context("Quick Sync selected GPU is absent from DXGI")?;

        let api = Api::load()?;
        let loader = (api.load)();
        ensure!(!loader.is_null(), "no VPL dispatcher");
        let mut decoder = Self {
            api,
            loader,
            session: null_mut(),
            codec,
            initialized: false,
            external: None,
            timings: None,
            pending_pictures: 0,
            damaged: 0,
            buffer: Vec::new(),
            tiles: Default::default(),
            group_reported: false,
        };

        for (name, value) in [
            (
                c"mfxImplDescription.Impl",
                variant_u32(MFX_IMPL_TYPE_HARDWARE as u32),
            ),
            (
                c"mfxImplDescription.AccelerationMode",
                variant_u32(MFX_ACCEL_MODE_VIA_D3D11 as u32),
            ),
            (c"DXGIAdapterIndex", variant_u32(adapter_index)),
            (
                c"mfxHandleType",
                variant_u32(MFX_HANDLE_D3D11_DEVICE as u32),
            ),
            (c"mfxHDL", variant_pointer(device.as_raw())),
        ] {
            decoder.filter(name.to_bytes_with_nul(), value)?;
        }
        check(
            (decoder.api.create)(loader, 0, &mut decoder.session),
            "create_selected_gpu_session",
        )?;
        ensure!(!decoder.session.is_null(), "Quick Sync null session");

        Ok(decoder)
    }
    unsafe fn filter(&self, name: &[u8], value: mfxVariant) -> Result<()> {
        let config = (self.api.config)(self.loader);
        ensure!(!config.is_null(), "Quick Sync null filter config");
        check(
            (self.api.filter)(config, name.as_ptr(), value),
            "filter_selected_gpu",
        )
    }

    fn input(&mut self, bytes: &[u8]) -> Result<mfxBitstream> {
        ensure!(!bytes.is_empty(), "empty sample");
        let capacity = bytes
            .len()
            .checked_add(8)
            .context("oversized compressed input")?;
        let blocks = capacity.div_ceil(32);
        if self.buffer.len() < blocks {
            self.buffer.resize(blocks, Block { _bytes: [0; 32] });
        }
        let ptr = self.buffer.as_mut_ptr().cast::<u8>();
        // Each aligned block contains 32 initialized bytes. No resize until VPL returns.
        let aligned = unsafe { std::slice::from_raw_parts_mut(ptr, capacity) };
        let grouped = if matches!(self.codec, Codec::Av1) {
            self.tiles.write_group(bytes, aligned)
        } else {
            None
        };
        let len = grouped.unwrap_or_else(|| {
            aligned[..bytes.len()].copy_from_slice(bytes);
            bytes.len()
        });
        if grouped.is_some() && !self.group_reported {
            crate::event_log::record(
                "INFO",
                "av1_vpl_tile_group",
                serde_json::json!({"input_groups":2,"decoder_groups":1}),
            );
            self.group_reported = true;
        }
        let len = u32::try_from(len)?;
        Ok(mfxBitstream {
            Data: ptr,
            DataLength: len,
            MaxLength: len,
            DataFlag: MFX_BITSTREAM_COMPLETE_FRAME as u16,
            ..Default::default()
        })
    }
    unsafe fn parameters(&self, bs: &mut mfxBitstream) -> Result<mfxVideoParam> {
        let mut p = mfxVideoParam::default();
        p.__bindgen_anon_1.mfx.CodecId = match self.codec {
            Codec::Av1 => MFX_CODEC_AV1 as u32,
            Codec::Hevc => MFX_CODEC_HEVC as u32,
            Codec::H264 => MFX_CODEC_AVC as u32,
        };
        check((self.api.header)(self.session, bs, &mut p), "decode header")?;
        p.IOPattern = MFX_IOPATTERN_OUT_VIDEO_MEMORY as u16;
        p.AsyncDepth = 1;
        let mut supported = mfxVideoParam::default();
        supported.__bindgen_anon_1.mfx.CodecId = p.__bindgen_anon_1.mfx.CodecId;
        check(
            (self.api.query)(self.session, &mut p, &mut supported),
            "query",
        )?;

        Ok(p)
    }
    pub(super) fn direct_target(&self) -> Option<&ID3D11Texture2D> {
        self.external.as_ref()?.textures.first()
    }
    pub(super) unsafe fn prepare_direct(
        &mut self,
        device: &ID3D11Device,
        startup: &[u8],
    ) -> Result<()> {
        ensure!(
            !self.initialized && self.external.is_none(),
            "decoder already initialized"
        );
        let started = std::time::Instant::now();
        let mut stage = "header";
        let result = (|| -> Result<()> {
            let mut bs = self.input(startup)?;
            let mut p = self.parameters(&mut bs)?;
            stage = "allocator";
            pool::Pool::install(self, device, &mut p)?;
            stage = "initialize";
            check((self.api.init)(self.session, &mut p), "direct initialize")?;
            self.initialized = true;
            stage = "ready";
            Ok(())
        })();
        crate::event_log::record(
            if result.is_ok() { "INFO" } else { "WARN" },
            "video_vpl_direct_setup",
            serde_json::json!({"stage":stage,"elapsed_us":started.elapsed().as_micros(),"surfaces":self.external.as_ref().map(|p|p.textures.len())}),
        );
        result
    }
    pub(super) unsafe fn decode(
        &mut self,
        bytes: &[u8],
        consume: impl FnOnce(&ID3D11Texture2D, u32, u32, crate::direct_output::Lease) -> Result<()>,
    ) -> Result<()> {
        let mut bs = self.input(bytes)?;
        if !self.initialized {
            let len = bs.DataLength;
            let mut p = self.parameters(&mut bs)?;
            check((self.api.init)(self.session, &mut p), "initialize")?;
            self.initialized = true;
            bs.DataOffset = 0;
            bs.DataLength = len;
        }
        let mut frame = null_mut();
        let mut sync = null_mut();
        self.timings = None;
        let before = crate::event_log::enabled().then(std::time::Instant::now);
        let work = match self.external.as_mut() {
            Some(pool) => pool.work()?,
            None => null_mut(),
        };
        let code = (self.api.decode)(self.session, &mut bs, work, &mut frame, &mut sync);
        let submit = before.map(|at| at.elapsed());
        if code == MFX_ERR_MORE_DATA {
            // Complete low-delay pictures only. Allow startup buffering but
            // never keep a selected decoder indefinitely without output.
            ensure!(self.pending_pictures < 3, "oneVPL produced no picture");
            self.pending_pictures += 1;
            return Ok(());
        }
        self.pending_pictures = 0;
        ensure!(!frame.is_null(), "missing decoded frame");
        if let Some(pool) = &self.external {
            check(code, "external decode")?;
            let start = submit.map(|_| std::time::Instant::now());
            let (texture, lease) = pool.finish(self.session, frame, sync)?;
            self.timings = submit.zip(start.map(|at| at.elapsed()));
            validate_output(self.codec, (*frame).Data.Corrupted, &mut self.damaged)?;
            let crop = (*frame).Info.__bindgen_anon_1.__bindgen_anon_1;
            ensure!(
                crop.CropX == 0 && crop.CropY == 0,
                "unsupported crop origin"
            );
            return consume(texture, crop.CropW.into(), crop.CropH.into(), lease);
        }
        let interface = (*frame)
            .__bindgen_anon_1
            .FrameInterface
            .as_ref()
            .context("missing VPL interface")?;
        let lease = Lease(frame, interface.Release.context("missing release")?);
        check(code, "decode")?;
        let sync_start = submit.map(|_| std::time::Instant::now());
        check(
            interface.Synchronize.context("missing sync")?(frame, 2000),
            "sync",
        )?;
        self.timings = submit.zip(sync_start.map(|at| at.elapsed()));
        // Synchronize completes before reading status. Do not map the surface
        // or hand damaged AV1 output to the presenter.
        validate_output(self.codec, (*frame).Data.Corrupted, &mut self.damaged)?;
        let mut raw = null_mut();
        let mut kind = 0;
        check(
            interface.GetNativeHandle.context("missing handle")?(frame, &mut raw, &mut kind),
            "texture",
        )?;
        ensure!(kind == MFX_RESOURCE_DX11_TEXTURE, "not DX11");
        let texture = ID3D11Texture2D::from_raw_borrowed(&raw).context("empty texture")?;
        let crop = (*frame).Info.__bindgen_anon_1.__bindgen_anon_1;
        ensure!(
            crop.CropX == 0 && crop.CropY == 0,
            "unsupported crop origin"
        );
        consume(
            texture,
            crop.CropW.into(),
            crop.CropH.into(),
            crate::direct_output::Lease::Intel { _frame: lease },
        )
    }
}
#[derive(Debug)]
pub(super) struct DamagedAv1(pub u16);
impl DamagedAv1 {
    pub(super) fn major(&self) -> bool {
        self.0 & ((MFX_CORRUPTION_MAJOR | MFX_CORRUPTION_REFERENCE_FRAME) as u16) != 0
    }
}
impl std::fmt::Display for DamagedAv1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("oneVPL reported damaged AV1 output")
    }
}
impl std::error::Error for DamagedAv1 {}
fn validate_output(codec: Codec, flags: u16, count: &mut u8) -> Result<()> {
    if codec == Codec::Av1 && flags != 0 {
        ensure!(*count < 3, "persistent AV1 corruption in oneVPL");
        *count += 1;
        return Err(DamagedAv1(flags).into());
    }
    *count = 0;
    Ok(())
}
#[test]
fn damaged_av1_is_distinct_from_device_failure() {
    let mut count = 0;
    for bits in [1, 2, 16] {
        let error = validate_output(Codec::Av1, bits, &mut count).unwrap_err();
        let damage = error.downcast_ref::<DamagedAv1>().unwrap();
        assert_eq!(damage.0, bits);
        assert_eq!(damage.major(), bits != 1);
    }
    assert!(!validate_output(Codec::Av1, 18, &mut count)
        .unwrap_err()
        .is::<DamagedAv1>());
    assert!(validate_output(Codec::Av1, 0, &mut count).is_ok());
    assert_eq!(count, 0);
    assert!(validate_output(Codec::Hevc, 2, &mut count).is_ok());
}
fn check(status: mfxStatus, step: &str) -> Result<()> {
    ensure!(status == MFX_ERR_NONE, "oneVPL {step}: {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    thread_local! {static COUNTS:Cell<(usize,usize,usize)>=const {Cell::new((0,0,0))};}
    unsafe extern "C" fn load() -> mfxLoader {
        std::ptr::dangling_mut()
    }
    unsafe extern "C" fn unload(_: mfxLoader) {}
    unsafe extern "C" fn config(_: mfxLoader) -> mfxConfig {
        std::ptr::dangling_mut()
    }
    unsafe extern "C" fn filter(_: mfxConfig, _: *const u8, _: mfxVariant) -> mfxStatus {
        MFX_ERR_NONE
    }
    unsafe extern "C" fn create(_: mfxLoader, _: u32, _: *mut mfxSession) -> mfxStatus {
        MFX_ERR_UNSUPPORTED
    }
    unsafe extern "C" fn close(_: mfxSession) -> mfxStatus {
        MFX_ERR_NONE
    }
    unsafe extern "C" fn header(
        _: mfxSession,
        b: *mut mfxBitstream,
        p: *mut mfxVideoParam,
    ) -> mfxStatus {
        let c = (*p).__bindgen_anon_1.mfx.CodecId;
        COUNTS.with(|v| v.set((c as usize, 0, 0)));
        (*b).DataOffset = 1;
        MFX_ERR_NONE
    }
    unsafe extern "C" fn query(
        session: mfxSession,
        p: *mut mfxVideoParam,
        out: *mut mfxVideoParam,
    ) -> mfxStatus {
        if (*out).__bindgen_anon_1.mfx.CodecId != (*p).__bindgen_anon_1.mfx.CodecId {
            return MFX_ERR_UNSUPPORTED;
        }
        init(session, p)
    }
    unsafe extern "C" fn init(_: mfxSession, p: *mut mfxVideoParam) -> mfxStatus {
        if (*p).AsyncDepth != 1 || (*p).IOPattern != MFX_IOPATTERN_OUT_VIDEO_MEMORY as u16 {
            return MFX_ERR_UNSUPPORTED;
        }
        MFX_ERR_NONE
    }
    unsafe extern "C" fn decode(
        _: mfxSession,
        b: *mut mfxBitstream,
        _: *mut mfxFrameSurface1,
        _: *mut *mut mfxFrameSurface1,
        _: *mut mfxSyncPoint,
    ) -> mfxStatus {
        if (*b).DataOffset != 0 || !((*b).Data as usize).is_multiple_of(32) {
            return MFX_ERR_UNSUPPORTED;
        }
        COUNTS.with(|v| v.set((v.get().0, v.get().1 + 1, (*b).DataLength as usize)));
        MFX_ERR_MORE_DATA
    }
    #[test]
    fn headers_use_selected_codec_and_keep_input_aligned() {
        for (codec, id) in [
            (Codec::H264, MFX_CODEC_AVC),
            (Codec::Hevc, MFX_CODEC_HEVC),
            (Codec::Av1, MFX_CODEC_AV1),
        ] {
            let api = Api {
                load,
                unload,
                config,
                filter,
                create,
                close,
                header,
                query,
                init,
                decode,
                _library: None,
            };
            let mut d = Decoder {
                api,
                session: std::ptr::dangling_mut(),
                loader: std::ptr::dangling_mut(),
                codec,
                buffer: vec![],
                tiles: Default::default(),
                group_reported: false,
                initialized: false,
                external: None,
                timings: None,
                pending_pictures: 0,
                damaged: 0,
            };
            unsafe {
                assert!(d.decode(&[], |_, _, _, _| Ok(())).is_err());
                for n in [65, 4, 256] {
                    d.decode(&vec![1; n], |_, _, _, _| panic!("no output expected"))
                        .unwrap();
                }
                assert_eq!(COUNTS.with(Cell::get), (id as usize, 3, 256));
                assert!(d
                    .decode(&[1; 64], |_, _, _, _| panic!("no picture"))
                    .is_err());
                assert!(check(MFX_WRN_PARTIAL_ACCELERATION, "test").is_err());
            }
        }
    }
}
