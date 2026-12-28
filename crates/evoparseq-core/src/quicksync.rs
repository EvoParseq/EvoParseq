//! Intel's documented oneVPL dispatcher and D3D11 external-allocator API.
//! One in-flight frame on the capture worker; no CPU pixel mapping/upload.
use crate::config::{Video, VideoCodec};
use anyhow::{ensure, Context, Result};
use evoparseq_native_encode_sys::vpl::*;
use std::{
    cell::Cell,
    collections::HashMap,
    ffi::c_void,
    ptr::null_mut,
    sync::Mutex,
    time::{Duration, Instant},
};
use windows::{
    core::{IUnknown, Interface},
    Win32::{
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
        Media::MediaFoundation::IMFSample,
    },
};

fn codec_id(codec: VideoCodec) -> u32 {
    match codec {
        VideoCodec::H264 => MFX_CODEC_AVC as u32,
        VideoCodec::Hevc => MFX_CODEC_HEVC as u32,
        VideoCodec::Av1 => MFX_CODEC_AV1 as u32,
    }
}
fn check(code: mfxStatus, step: &str) -> Result<()> {
    if code != MFX_ERR_NONE {
        log::warn!(target:crate::diagnostics::TARGET,"qsv_stage={step} status={code}");
    }
    // Positive warnings are inspected by the caller through GetVideoParam;
    // IN_EXECUTION/DEVICE_BUSY are not successful completion.
    ensure!(
        code == MFX_ERR_NONE || code == MFX_WRN_INCOMPATIBLE_VIDEO_PARAM,
        "Quick Sync {step} failed (status={code})"
    );
    Ok(())
}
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
    handle: unsafe extern "C" fn(mfxSession, mfxHandleType, *mut mfxHDL) -> mfxStatus => "MFXVideoCORE_GetHandle",
    allocator: unsafe extern "C" fn(mfxSession, *mut mfxFrameAllocator) -> mfxStatus => "MFXVideoCORE_SetFrameAllocator",
    init: unsafe extern "C" fn(mfxSession, *mut mfxVideoParam) -> mfxStatus => "MFXVideoENCODE_Init",
    query: unsafe extern "C" fn(mfxSession, *mut mfxVideoParam, *mut mfxVideoParam) -> mfxStatus => "MFXVideoENCODE_Query",
    params: unsafe extern "C" fn(mfxSession, *mut mfxVideoParam) -> mfxStatus => "MFXVideoENCODE_GetVideoParam",
    close_encoder: unsafe extern "C" fn(mfxSession) -> mfxStatus => "MFXVideoENCODE_Close",
    reset: unsafe extern "C" fn(mfxSession, *mut mfxVideoParam) -> mfxStatus => "MFXVideoENCODE_Reset",
    encode: unsafe extern "C" fn(mfxSession, *mut mfxEncodeCtrl, *mut mfxFrameSurface1, *mut mfxBitstream, *mut mfxSyncPoint) -> mfxStatus => "MFXVideoENCODE_EncodeFrameAsync",
    sync: unsafe extern "C" fn(mfxSession, mfxSyncPoint, u32) -> mfxStatus => "MFXVideoCORE_SyncOperation",
}

const SLICE: u16 = MFX_PARTIAL_BITSTREAM_SLICE as u16;
const BLOCK: u16 = MFX_PARTIAL_BITSTREAM_BLOCK as u16;
const ANY: u16 = MFX_PARTIAL_BITSTREAM_ANY as u16;
const BLOCK_BYTES: u32 = 8192;

fn partial_modes(codec: VideoCodec, enabled: bool) -> &'static [u16] {
    match (codec, enabled) {
        (VideoCodec::Av1, true) => &[SLICE, BLOCK, ANY],
        (VideoCodec::Hevc, true) => &[SLICE],
        _ => &[],
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    Standard,
    Tiles,
    MinimalTiles,
    Minimal,
}
fn probes(codec: VideoCodec) -> &'static [Probe] {
    if codec == VideoCodec::Av1 {
        &[Probe::Tiles, Probe::MinimalTiles, Probe::Minimal]
    } else {
        &[Probe::Standard]
    }
}
struct Parameters {
    raw: mfxVideoParam,
    coding: Box<mfxExtCodingOption2>,
    signal: Box<mfxExtVideoSignalInfo>,
    partial: Box<mfxExtPartialBitstreamParam>,
    tiles: Box<mfxExtAV1TileParam>,
    probe: Option<Probe>,
    extensions: Box<[*mut mfxExtBuffer; 4]>,
}
impl Parameters {
    fn new(video: Video, rows: u32) -> Self {
        // SAFETY: all unions are the documented AVC/progressive-frame members;
        // generated POD defaults zero reserved fields before selecting them.
        unsafe {
            let mut raw = mfxVideoParam {
                AsyncDepth: 1,
                IOPattern: MFX_IOPATTERN_IN_VIDEO_MEMORY as u16,
                ..Default::default()
            };
            let mut mfx = mfxInfoMFX {
                CodecId: codec_id(video.codec),
                CodecProfile: match video.codec {
                    VideoCodec::H264 => MFX_PROFILE_AVC_HIGH,
                    VideoCodec::Hevc if video.full_chroma => MFX_PROFILE_HEVC_REXT,
                    VideoCodec::Hevc if video.is_10bit() => MFX_PROFILE_HEVC_MAIN10,
                    VideoCodec::Hevc => MFX_PROFILE_HEVC_MAIN,
                    VideoCodec::Av1 => MFX_PROFILE_AV1_MAIN,
                } as u16,
                ..Default::default()
            };
            let info = &mut mfx.FrameInfo;
            info.FourCC = if video.is_10bit() {
                info.BitDepthLuma = 10;
                info.BitDepthChroma = 10;
                info.Shift = u16::from(!video.full_chroma);
                if video.full_chroma {
                    MFX_FOURCC_Y410 as u32
                } else {
                    MFX_FOURCC_P010 as u32
                }
            } else if video.full_chroma {
                MFX_FOURCC_AYUV as u32
            } else {
                MFX_FOURCC_NV12 as u32
            };
            info.ChromaFormat = if video.full_chroma {
                MFX_CHROMAFORMAT_YUV444 as u16
            } else {
                MFX_CHROMAFORMAT_YUV420 as u16
            };
            info.PicStruct = MFX_PICSTRUCT_PROGRESSIVE as u16;
            info.FrameRateExtN = video.fps;
            info.FrameRateExtD = 1;
            info.__bindgen_anon_1.__bindgen_anon_1.Width = video.width.div_ceil(16) as u16 * 16;
            info.__bindgen_anon_1.__bindgen_anon_1.Height = video.height.div_ceil(16) as u16 * 16;
            info.__bindgen_anon_1.__bindgen_anon_1.CropW = video.width as u16;
            info.__bindgen_anon_1.__bindgen_anon_1.CropH = video.height as u16;
            let options = &mut mfx.__bindgen_anon_1.__bindgen_anon_1;
            options.TargetUsage = MFX_TARGETUSAGE_BALANCED as u16;
            options.GopPicSize = u16::MAX;
            options.GopRefDist = 1;
            options.GopOptFlag = MFX_GOP_STRICT as u16;
            options.RateControlMethod = MFX_RATECONTROL_CBR as u16;
            options.NumRefFrame = 1;
            options.NumSlice = if rows == 0 {
                1
            } else {
                video.height.div_ceil(16).div_ceil(rows) as u16
            };
            raw.__bindgen_anon_1.mfx = mfx;
            let mut coding = Box::<mfxExtCodingOption2>::default();
            coding.Header = mfxExtBuffer {
                BufferId: MFX_EXTBUFF_CODING_OPTION2 as u32,
                BufferSz: std::mem::size_of::<mfxExtCodingOption2>() as u32,
            };
            if video.codec != VideoCodec::Av1 {
                coding.RepeatPPS = MFX_CODINGOPTION_ON as u16;
            }
            coding.BRefType = MFX_B_REF_OFF as u16;
            // CBR, depth 1, no B frames and no look-ahead: no future-frame wait.
            coding.LookAheadDepth = 0;
            if rows != 0 {
                coding.NumMbPerSlice =
                    (video.width.div_ceil(16) * rows).min(u16::MAX as u32) as u16;
            }
            let mut signal = Box::<mfxExtVideoSignalInfo>::default();
            signal.Header = mfxExtBuffer {
                BufferId: MFX_EXTBUFF_VIDEO_SIGNAL_INFO as u32,
                BufferSz: std::mem::size_of::<mfxExtVideoSignalInfo>() as u32,
            };
            signal.VideoFormat = 5;
            signal.VideoFullRange = 0;
            signal.ColourDescriptionPresent = 1;
            signal.ColourPrimaries = if video.hdr { 9 } else { 1 };
            signal.TransferCharacteristics = if video.hdr { 16 } else { 1 };
            signal.MatrixCoefficients = if video.hdr { 9 } else { 1 };
            let mut partial = Box::<mfxExtPartialBitstreamParam>::default();
            partial.Header = mfxExtBuffer {
                BufferId: MFX_EXTBUFF_PARTIAL_BITSTREAM_PARAM as u32,
                BufferSz: std::mem::size_of::<mfxExtPartialBitstreamParam>() as u32,
            };
            partial.Granularity = MFX_PARTIAL_BITSTREAM_SLICE as u16;
            let mut tiles = Box::<mfxExtAV1TileParam>::default();
            tiles.Header = mfxExtBuffer {
                BufferId: MFX_EXTBUFF_AV1_TILE_PARAM as u32,
                BufferSz: std::mem::size_of::<mfxExtAV1TileParam>() as u32,
            };
            tiles.NumTileRows = 1;
            tiles.NumTileColumns = 2;
            tiles.NumTileGroups = 2;
            let mut extensions = Box::new([
                &mut coding.Header as *mut _,
                &mut signal.Header as *mut _,
                &mut partial.Header as *mut _,
                &mut tiles.Header as *mut _,
            ]);
            raw.ExtParam = extensions.as_mut_ptr();
            raw.NumExtParam = 2;
            let mut result = Self {
                raw,
                coding,
                signal,
                partial,
                tiles,
                probe: None,
                extensions,
            };
            result.bitrate(video);
            result
        }
    }
    fn tile_grid(&self) -> (u16, u16, u16) {
        (
            self.tiles.NumTileRows,
            self.tiles.NumTileColumns,
            self.tiles.NumTileGroups,
        )
    }
    fn enable_partial(&mut self, mode: u16, probe: Probe) {
        self.probe = Some(probe);
        // Keep VUI for all profiles, including HDR. Minimal probes omit CodingOption2.
        let range = match probe {
            Probe::Standard => 0..3,
            Probe::Tiles => 0..4,
            Probe::MinimalTiles => 1..4,
            Probe::Minimal => 1..3,
        };
        self.raw.NumExtParam = range.len() as u16;
        self.raw.ExtParam = self.extensions[range].as_mut_ptr();
        self.partial.Granularity = mode;
        self.partial.BlockSize = if mode == BLOCK { BLOCK_BYTES } else { 0 };
        if probe == Probe::Standard && mode != SLICE {
            return;
        }
        // SAFETY: the encoder option union is the same member used by new().
        unsafe {
            let options = &mut self
                .raw
                .__bindgen_anon_1
                .mfx
                .__bindgen_anon_1
                .__bindgen_anon_1;
            options.NumSlice = if probe == Probe::Standard { 2 } else { 0 };
            if matches!(probe, Probe::Minimal | Probe::MinimalTiles) {
                options.GopOptFlag = 0;
                options.NumRefFrame = 0;
                options.TargetUsage = 0;
            }
        }
    }
    fn bitrate(&mut self, video: Video) {
        let kbps = video.bitrate.div_ceil(1000);
        let multiplier = kbps.div_ceil(u16::MAX as u32).max(1);
        // SAFETY: CodecId AVC selects the encoding options of this public union.
        unsafe {
            let mfx = &mut self.raw.__bindgen_anon_1.mfx;
            mfx.BRCParamMultiplier = multiplier as u16;
            let options = &mut mfx.__bindgen_anon_1.__bindgen_anon_1;
            options.__bindgen_anon_2.TargetKbps = kbps.div_ceil(multiplier) as u16;
            options.__bindgen_anon_3.MaxKbps = kbps.div_ceil(multiplier) as u16;
            let kb = video
                .bitrate
                .div_ceil(video.fps * 8000)
                .div_ceil(multiplier)
                .max(1) as u16;
            options.BufferSizeInKB = kb;
            options.__bindgen_anon_1.InitialDelayInKB = kb;
        }
    }
    // GetVideoParam supplies the negotiated allocation, delay and unit scale.
    // Recomputing those on every CBR adjustment can invalidate a live reset.
    fn retarget(&mut self, bitrate: u32) -> Option<bool> {
        // SAFETY: this parameter block has been verified as CBR by read_parameters.
        unsafe {
            let mfx = &mut self.raw.__bindgen_anon_1.mfx;
            let unit = u32::from(mfx.BRCParamMultiplier.max(1)) * 1000;
            let target = u16::try_from(bitrate.div_ceil(unit)).ok()?;
            let options = &mut mfx.__bindgen_anon_1.__bindgen_anon_1;
            if options.__bindgen_anon_2.TargetKbps == target {
                return Some(false);
            }
            options.__bindgen_anon_2.TargetKbps = target;
            options.__bindgen_anon_3.MaxKbps = target;
            Some(true)
        }
    }
    fn verify(&self, video: Video) -> Result<()> {
        // SAFETY: AVC encoding parameters were requested/returned by oneVPL.
        unsafe {
            let mfx = &self.raw.__bindgen_anon_1.mfx;
            let options = &mfx.__bindgen_anon_1.__bindgen_anon_1;
            let crop = &mfx.FrameInfo.__bindgen_anon_1.__bindgen_anon_1;
            ensure!(
                self.raw.AsyncDepth == 1
                    && self.raw.IOPattern == MFX_IOPATTERN_IN_VIDEO_MEMORY as u16
                    && mfx.CodecId == codec_id(video.codec)
                    && mfx.FrameInfo.FourCC
                        == if video.is_10bit() && video.full_chroma {
                            MFX_FOURCC_Y410 as u32
                        } else if video.is_10bit() {
                            MFX_FOURCC_P010 as u32
                        } else if video.full_chroma {
                            MFX_FOURCC_AYUV as u32
                        } else {
                            MFX_FOURCC_NV12 as u32
                        }
                    && crop.CropW as u32 == video.width
                    && crop.CropH as u32 == video.height
                    && mfx.FrameInfo.FrameRateExtN == video.fps
                    && mfx.FrameInfo.FrameRateExtD == 1
                    && options.GopRefDist == 1
                    && options.RateControlMethod == MFX_RATECONTROL_CBR as u16
                    && self.coding.LookAheadDepth == 0
                    && self.signal.VideoFullRange == 0,
                "Quick Sync did not preserve the low-latency GPU contract"
            );
        }
        Ok(())
    }
}

struct Surface {
    texture: ID3D11Texture2D,
}
struct Allocation {
    _surfaces: Box<[Surface]>,
    ids: Box<[mfxMemId]>,
}
struct Allocator {
    device: ID3D11Device,
    allocations: Mutex<HashMap<usize, Allocation>>,
}
unsafe extern "C" fn allocate(
    this: mfxHDL,
    request: *mut mfxFrameAllocRequest,
    response: *mut mfxFrameAllocResponse,
) -> mfxStatus {
    if this.is_null() || request.is_null() || response.is_null() {
        return MFX_ERR_NULL_PTR;
    }
    // SAFETY: oneVPL calls with the stable boxed allocator and valid API structs.
    unsafe {
        let allocator = &*this.cast::<Allocator>();
        let request = &*request;
        if (request.Info.FourCC != MFX_FOURCC_NV12 as u32
            && request.Info.FourCC != MFX_FOURCC_P010 as u32
            && request.Info.FourCC != MFX_FOURCC_Y410 as u32
            && request.Info.FourCC != MFX_FOURCC_AYUV as u32)
            || request.Type as i32 & MFX_MEMTYPE_SYSTEM_MEMORY != 0
            || request.NumFrameSuggested == 0
            || request.NumFrameSuggested > 32
            || request.NumFrameSuggested < request.NumFrameMin
        {
            return MFX_ERR_UNSUPPORTED;
        }
        let dimensions = request.Info.__bindgen_anon_1.__bindgen_anon_1;
        if dimensions.Width == 0 || dimensions.Height == 0 {
            return MFX_ERR_UNSUPPORTED;
        }
        let mut surfaces = Vec::new();
        let bind = if request.Type as i32 & MFX_MEMTYPE_VIDEO_MEMORY_PROCESSOR_TARGET != 0 {
            D3D11_BIND_RENDER_TARGET
        } else {
            D3D11_BIND_DECODER
        };
        for _ in 0..request.NumFrameSuggested {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: dimensions.Width as u32,
                Height: dimensions.Height as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: if request.Info.FourCC == MFX_FOURCC_Y410 as u32 {
                    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_Y410
                } else if request.Info.FourCC == MFX_FOURCC_AYUV as u32 {
                    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_AYUV
                } else if request.Info.FourCC == MFX_FOURCC_P010 as u32 {
                    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_P010
                } else {
                    DXGI_FORMAT_NV12
                },
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind.0 as u32,
                ..Default::default()
            };
            let mut texture = None;
            if allocator
                .device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .is_err()
            {
                return MFX_ERR_MEMORY_ALLOC;
            }
            let Some(texture) = texture else {
                return MFX_ERR_MEMORY_ALLOC;
            };
            surfaces.push(Surface { texture });
        }
        // Box the contiguous array before exposing stable MemId addresses.
        let mut surfaces = surfaces.into_boxed_slice();
        let mut ids: Box<[_]> = surfaces
            .iter_mut()
            .map(|s| (s as *mut Surface).cast::<c_void>())
            .collect();
        let key = ids.as_mut_ptr() as usize;
        let Ok(mut allocations) = allocator.allocations.lock() else {
            return MFX_ERR_UNKNOWN;
        };
        (*response).AllocId = request.__bindgen_anon_1.AllocId;
        (*response).mids = ids.as_mut_ptr();
        (*response).NumFrameActual = ids.len() as u16;
        allocations.insert(
            key,
            Allocation {
                _surfaces: surfaces,
                ids,
            },
        );
        MFX_ERR_NONE
    }
}
unsafe extern "C" fn lock(_: mfxHDL, _: mfxMemId, _: *mut mfxFrameData) -> mfxStatus {
    MFX_ERR_UNSUPPORTED
}
unsafe extern "C" fn unlock(_: mfxHDL, _: mfxMemId, _: *mut mfxFrameData) -> mfxStatus {
    MFX_ERR_NONE
}
unsafe extern "C" fn handle(_: mfxHDL, mid: mfxMemId, out: *mut mfxHDL) -> mfxStatus {
    if mid.is_null() || out.is_null() {
        return MFX_ERR_NULL_PTR;
    }
    // SAFETY: MemId is a stable Surface (input or reconstructed). As in Intel's
    // D3D11 allocator sample, GetHDL returns a borrowed texture + subresource pair;
    // the external allocator owns the texture until Free/session close.
    unsafe {
        let surface = &*mid.cast::<Surface>();
        *out.cast::<mfxHDLPair>() = mfxHDLPair {
            first: surface.texture.as_raw(),
            second: null_mut(),
        };
    }
    MFX_ERR_NONE
}
unsafe extern "C" fn free(this: mfxHDL, response: *mut mfxFrameAllocResponse) -> mfxStatus {
    if this.is_null() || response.is_null() {
        return MFX_ERR_NULL_PTR;
    }
    // SAFETY: oneVPL returns the same response array that allocate handed out.
    unsafe {
        let allocator = &*this.cast::<Allocator>();
        let Ok(mut allocations) = allocator.allocations.lock() else {
            return MFX_ERR_UNKNOWN;
        };
        let key = (*response).mids as usize;
        if !allocations
            .get(&key)
            .is_some_and(|a| a.ids.len() == (*response).NumFrameActual as usize)
        {
            return MFX_ERR_INVALID_HANDLE;
        }
        allocations.remove(&key);
        (*response).mids = null_mut();
        (*response).NumFrameActual = 0;
        MFX_ERR_NONE
    }
}
// Display-order AVC accepts forced key pictures only. GopRefDist=1
// still disables B frames; oneVPL picks the inter type after each reset.
fn picture_type(codec: VideoCodec, key: bool) -> u16 {
    if key {
        (MFX_FRAMETYPE_I | MFX_FRAMETYPE_IDR | MFX_FRAMETYPE_REF) as u16
    } else if codec == VideoCodec::H264 {
        MFX_FRAMETYPE_UNKNOWN as u16
    } else {
        (MFX_FRAMETYPE_P | MFX_FRAMETYPE_REF) as u16
    }
}
#[test]
fn avc_uses_display_order_without_forcing_inter_frames() {
    for codec in [VideoCodec::H264, VideoCodec::Av1, VideoCodec::Hevc] {
        assert_ne!(picture_type(codec, true) & MFX_FRAMETYPE_IDR as u16, 0);
        let inter = picture_type(codec, false);
        if codec == VideoCodec::H264 {
            assert_eq!(inter, 0);
        } else {
            assert_eq!(inter, (MFX_FRAMETYPE_P | MFX_FRAMETYPE_REF) as u16);
        }
    }
}
struct Input {
    frame: Box<mfxFrameSurface1>,
    _sample: Option<IMFSample>,
}
// mfxBitstream requires 32-byte-aligned compressed storage. This is not a
// decoded-frame buffer and never contains CPU-readback pixels.
#[repr(C, align(32))]
#[derive(Clone)]
struct Block([u8; 32]);
pub(crate) struct Encoder {
    session: mfxSession,
    loader: mfxLoader,
    parameters: Parameters,
    allocator: Box<Allocator>,
    callbacks: Box<mfxFrameAllocator>,
    input: Option<Input>,
    surfaces: [Option<Box<Surface>>; 2],
    bitstream: Box<mfxBitstream>,
    control: Box<mfxEncodeCtrl>,
    bytes: Vec<Block>,
    video: Video,
    rows: u32,
    idr: Cell<bool>,
    order: u32,
    pending: Option<(mfxSyncPoint, u64, u8, usize, usize)>,
    // Last: all runtime work/handles/callbacks end before unloading the DLL.
    api: Api,
}
impl Encoder {
    pub fn open(device: &ID3D11Device, video: Video, rows: u32) -> Result<Self> {
        Self::open_mode(device, video, rows, true)
    }
    pub fn ensure_full(&mut self, device: &ID3D11Device) -> Result<()> {
        if self.parameters.probe.is_some() {
            *self = Self::open_mode(device, self.video, self.rows, false)?;
            log::info!(target:crate::diagnostics::TARGET,"qsv_av1_output=full_frame recovery=true");
        }
        Ok(())
    }
    fn open_mode(
        device: &ID3D11Device,
        video: Video,
        rows: u32,
        allow_partial: bool,
    ) -> Result<Self> {
        video.validate()?;
        // SAFETY: supported dispatcher functions, stable boxed API payloads and
        // the selected physical D3D11 device; all calls remain on capture worker.
        unsafe {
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
            Self::with_api(
                Api::load()?,
                device,
                adapter_index,
                video,
                rows,
                allow_partial,
            )
        }
    }
    unsafe fn with_api(
        api: Api,
        device: &ID3D11Device,
        adapter_index: u32,
        video: Video,
        rows: u32,
        allow_partial: bool,
    ) -> Result<Self> {
        let selected: IDXGIDevice = device.cast()?;
        let expected = selected.GetAdapter()?.GetDesc()?.AdapterLuid;
        let loader = (api.load)();
        ensure!(!loader.is_null(), "oneVPL loader failed");
        let mut encoder = Self {
            session: null_mut(),
            loader,
            parameters: Parameters::new(video, rows),
            allocator: Box::new(Allocator {
                device: device.clone(),
                allocations: Mutex::new(HashMap::new()),
            }),
            callbacks: Box::default(),
            input: None,
            surfaces: [None, None],
            bitstream: Box::default(),
            control: Box::default(),
            bytes: vec![Block([0; 32]); crate::protocol::MAX_FRAME / 32],
            video,
            rows,
            idr: Cell::new(true),
            order: 0,
            pending: None,
            api,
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
            encoder.filter(name.to_bytes_with_nul(), value)?;
        }
        check(
            (encoder.api.create)(loader, 0, &mut encoder.session),
            "create_selected_gpu_session",
        )?;
        ensure!(!encoder.session.is_null(), "Quick Sync null session");
        let mut attached = null_mut();
        check(
            (encoder.api.handle)(encoder.session, MFX_HANDLE_D3D11_DEVICE, &mut attached),
            "get_d3d11_device",
        )?;
        ensure!(
            !attached.is_null(),
            "Quick Sync returned a null D3D11 device"
        );
        let attached = ID3D11Device::from_raw_borrowed(&attached)
            .context("Quick Sync invalid D3D11 device")?;
        let actual: IDXGIDevice = attached.cast()?;
        let found = actual.GetAdapter()?.GetDesc()?.AdapterLuid;
        ensure!(
            expected.HighPart == found.HighPart && expected.LowPart == found.LowPart,
            "Quick Sync selected a different GPU"
        );
        ensure!(
            device.cast::<IUnknown>()?.as_raw() == attached.cast::<IUnknown>()?.as_raw(),
            "Quick Sync did not retain the supplied D3D11 device; original textures cannot be shared"
        );
        encoder.callbacks.pthis = (&mut *encoder.allocator as *mut Allocator).cast();
        encoder.callbacks.Alloc = Some(allocate);
        encoder.callbacks.Free = Some(free);
        encoder.callbacks.Lock = Some(lock);
        encoder.callbacks.Unlock = Some(unlock);
        encoder.callbacks.GetHDL = Some(handle);
        check(
            (encoder.api.allocator)(encoder.session, &mut *encoder.callbacks),
            "set_gpu_allocator",
        )?;
        if video.codec == VideoCodec::Av1 && allow_partial {
            let mut caps = mfxVideoParam::default();
            caps.__bindgen_anon_1.mfx.CodecId = codec_id(video.codec);
            let mut ext = mfxExtPartialBitstreamParam {
                Header: encoder.parameters.partial.Header,
                ..Default::default()
            };
            let mut header = &mut ext.Header as *mut _;
            caps.NumExtParam = 1;
            caps.ExtParam = &mut header;
            let status = (encoder.api.query)(encoder.session, null_mut(), &mut caps);
            log::info!(target:crate::diagnostics::TARGET,"qsv_partial_capability codec=Av1 query_status={status} granularity={}",ext.Granularity);
        }
        let mut partial = false;
        'probe: for &probe in probes(video.codec) {
            for &mode in partial_modes(video.codec, allow_partial) {
                let mut request = Parameters::new(video, rows);
                request.enable_partial(mode, probe);
                let mut answer = Parameters::new(video, rows);
                answer.enable_partial(mode, probe);
                let status =
                    (encoder.api.query)(encoder.session, &mut request.raw, &mut answer.raw);
                let supported = (status == MFX_ERR_NONE
                    || (video.codec == VideoCodec::Av1
                        && status == MFX_WRN_INCOMPATIBLE_VIDEO_PARAM))
                    && answer.raw.NumExtParam == request.raw.NumExtParam
                    && (!matches!(probe, Probe::Tiles | Probe::MinimalTiles)
                        || answer.tile_grid() == (1, 2, 2))
                    && answer.partial.Granularity == mode
                    && (mode != BLOCK || answer.partial.BlockSize == BLOCK_BYTES)
                    && answer.verify(video).is_ok();
                log::info!(target:crate::diagnostics::TARGET,"qsv_partial_probe codec={:?} profile={probe:?} granularity={mode} query_status={status} compatible={supported}",video.codec);
                if !supported {
                    continue;
                }
                let initialized = (encoder.api.init)(encoder.session, &mut request.raw);
                if initialized == MFX_ERR_NONE || initialized == MFX_WRN_INCOMPATIBLE_VIDEO_PARAM {
                    encoder.parameters = request;
                    partial = true;
                    break 'probe;
                }
                ensure!(initialized < 0, "unexpected partial initialization status");
                log::warn!(target:crate::diagnostics::TARGET,"qsv_partial_init granularity={mode} status={initialized}");
            }
        }
        if !partial {
            let rc = (encoder.api.init)(encoder.session, &mut encoder.parameters.raw);
            if rc == MFX_ERR_UNSUPPORTED {
                // A failed profile probe alone doesn't establish codec support.
                let mut caps = mfxVideoParam::default();
                caps.__bindgen_anon_1.mfx.CodecId = codec_id(video.codec);
                let support = (encoder.api.query)(encoder.session, null_mut(), &mut caps);
                log::warn!(target:crate::diagnostics::TARGET,"qsv_init={rc} codec_query={support}");
                ensure!(
                    support != MFX_ERR_UNSUPPORTED,
                    crate::config::EncoderIssue::Unsupported(video.codec)
                );
            }
            check(rc, "encoder_init")?;
        }
        encoder.read_parameters()?;
        log::info!(target:crate::diagnostics::TARGET,"qsv_partial_requested={partial} granularity={}",if partial {encoder.parameters.partial.Granularity}else{0});
        log::info!(target:crate::diagnostics::TARGET, "encoder_backend=intel_quicksync gpu_input=d3d11 async_depth=1 b_frames=0");
        Ok(encoder)
    }
    unsafe fn filter(&self, name: &[u8], value: mfxVariant) -> Result<()> {
        let config = (self.api.config)(self.loader);
        ensure!(!config.is_null(), "Quick Sync null filter config");
        check(
            (self.api.filter)(config, name.as_ptr(), value),
            "filter_selected_gpu",
        )
    }
    unsafe fn read_parameters(&mut self) -> Result<()> {
        check(
            (self.api.params)(self.session, &mut self.parameters.raw),
            "read_encoder_parameters",
        )?;
        self.parameters.verify(self.video)
    }
    pub fn slice_rows(&self) -> u32 {
        self.rows
    }
    pub fn request_keyframe(&self) {
        self.idr.set(true);
    }
    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        let video = Video {
            bitrate,
            ..self.video
        };
        video.validate()?;
        if bitrate == self.video.bitrate {
            return Ok(());
        }
        ensure!(self.pending.is_none(), "undrained Quick Sync output");
        self.change_rate(video)
            .context(crate::config::EncoderIssue::startup(video, true))?;
        self.video = video;
        Ok(())
    }
    fn change_rate(&mut self, video: Video) -> Result<()> {
        let selected_probe = self.parameters.probe;
        let partial = selected_probe.is_some();
        let mode = self.parameters.partial.Granularity;
        let change = self.parameters.retarget(video.bitrate);
        if change == Some(false) {
            return Ok(());
        }
        // SAFETY: no pending output. The session, allocator, callbacks and
        // source textures stay alive across component close and initialization.
        unsafe {
            let restart = if change.is_some() {
                let status = (self.api.reset)(self.session, &mut self.parameters.raw);
                if status == MFX_ERR_INCOMPATIBLE_VIDEO_PARAM {
                    log::warn!(target:crate::diagnostics::TARGET,"qsv_stage=reset_bitrate status={status} action=reinitialize");
                    true
                } else {
                    check(status, "reset_bitrate")?;
                    false
                }
            } else {
                true
            };
            if restart {
                // oneVPL Reset cannot grow the original allocation. Only
                // restart the encoder component, retaining the D3D11 session.
                let status = (self.api.close_encoder)(self.session);
                ensure!(
                    status == MFX_ERR_NONE,
                    "Quick Sync encoder close failed (status={status})"
                );
                self.parameters = Parameters::new(video, self.rows);
                if let Some(probe) = selected_probe {
                    self.parameters.enable_partial(mode, probe);
                }
                check(
                    (self.api.init)(self.session, &mut self.parameters.raw),
                    "reinit_bitrate",
                )?;
                self.order = 0;
                self.request_keyframe();
                log::info!(target:crate::diagnostics::TARGET,"qsv_stage=reinit_bitrate codec={:?} target_bps={} partial={partial}",video.codec,video.bitrate);
            }
            self.read_parameters()?;
        }
        Ok(())
    }
    pub fn encode(
        &mut self,
        sample: &IMFSample,
        texture: &ID3D11Texture2D,
        timestamp: u64,
    ) -> Result<(Vec<u8>, u64)> {
        ensure!(self.pending.is_none(), "undrained Quick Sync output");
        let ticks = timestamp
            .checked_mul(9)
            .context("Quick Sync timestamp overflow")?
            / 100;
        // SAFETY: input and bitstream storage stay boxed/alive until sync, or
        // until session close on any error. No stack-local async payloads escape.
        unsafe {
            ensure!(
                self.input.as_ref().is_none_or(|i| i.frame.Data.Locked == 0),
                "Quick Sync input is still locked"
            );
            // Reuse stable input metadata after synchronization; no per-frame
            // boxes, metadata queue or extra uncompressed-frame storage.
            // MemId is a resource identity: never remap it to another texture.
            // Keep at most the capture allocator's two original texture handles.
            let slot = if let Some(slot) = self.surfaces.iter().position(|s| {
                s.as_ref()
                    .is_some_and(|s| s.texture.as_raw() == texture.as_raw())
            }) {
                slot
            } else {
                let slot = self
                    .surfaces
                    .iter()
                    .position(Option::is_none)
                    .context("Quick Sync capture texture pool exceeds two surfaces")?;
                self.surfaces[slot] = Some(Box::new(Surface {
                    texture: texture.clone(),
                }));
                slot
            };
            let mid = std::ptr::from_mut(&mut **self.surfaces[slot].as_mut().unwrap()).cast();
            let input = self.input.get_or_insert_with(|| Input {
                frame: Box::default(),
                _sample: None,
            });
            *input.frame = mfxFrameSurface1::default();
            input.frame.Info = self.parameters.raw.__bindgen_anon_1.mfx.FrameInfo;
            input.frame.Data.MemId = mid;
            input.frame.Data.TimeStamp = ticks;
            input.frame.Data.FrameOrder = self.order;
            input._sample = Some(sample.clone());
            *self.bitstream = mfxBitstream {
                Data: self.bytes.as_mut_ptr().cast(),
                MaxLength: (self.bytes.len() * 32) as u32,
                ..Default::default()
            };
            let idr = self.idr.get();
            *self.control = mfxEncodeCtrl {
                FrameType: picture_type(self.video.codec, idr),
                ..Default::default()
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut sync = null_mut();
            loop {
                let input = self.input.as_mut().unwrap();
                let code = (self.api.encode)(
                    self.session,
                    &mut *self.control,
                    &mut *input.frame,
                    &mut *self.bitstream,
                    &mut sync,
                );
                if code == MFX_WRN_DEVICE_BUSY && sync.is_null() {
                    ensure!(
                        Instant::now() < deadline,
                        "Quick Sync device busy deadline elapsed"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                if code < 0 {
                    log::warn!(target:crate::diagnostics::TARGET,"qsv_submit_error codec={:?} status={code} key={idr} order={} target_bps={} locked={}",self.video.codec,self.order,self.video.bitrate,input.frame.Data.Locked);
                }
                check(code, "submit_picture")?;
                break;
            }
            ensure!(
                !sync.is_null(),
                "Quick Sync buffered input despite the low-latency contract"
            );
            let result = self.read_chunk(sync, ticks, 0, 0, 0)?;
            self.idr.set(false);
            self.order = self.order.wrapping_add(1);
            Ok((result, timestamp))
        }
    }
    pub fn drain_picture(&mut self) -> Result<Option<Vec<u8>>> {
        let Some((sync, ticks, index, base, used)) = self.pending.take() else {
            return Ok(None);
        };
        // SAFETY: only this worker drives the same outstanding operation.
        unsafe { self.read_chunk(sync, ticks, index, base, used).map(Some) }
    }
    unsafe fn read_chunk(
        &mut self,
        sync: mfxSyncPoint,
        ticks: u64,
        index: u8,
        base: usize,
        used: usize,
    ) -> Result<Vec<u8>> {
        // ANY reports progress at a sync timeout. Use one short blocking
        // wait, then a normal wait if the device has not produced any bytes.
        let any = self.parameters.probe.is_some() && self.parameters.partial.Granularity == ANY;
        let mut wait = if any && index < 15 { 1 } else { 2000 };
        let until = Instant::now() + Duration::from_secs(2);
        let mut consumed = used;
        let (last, range) = loop {
            let status = (self.api.sync)(self.session, sync, wait);
            if status == MFX_WRN_IN_EXECUTION && wait == 1 {
                wait = 1999;
                continue;
            }
            let last = status == MFX_ERR_NONE;
            ensure!(
                last || (status == MFX_ERR_NONE_PARTIAL_OUTPUT && self.parameters.probe.is_some()),
                "invalid Quick Sync output status {status}"
            );
            let start = self.bitstream.DataOffset as usize;
            let length = self.bitstream.DataLength as usize;
            let part = output_range(start, length, base, consumed, self.bytes.len() * 32)?;
            if last || index < 15 {
                break (last, part.start - (consumed - used)..part.end);
            }
            // Final wire slot: accumulate additional contiguous *compressed*
            // ranges in the original bitstream until the frame is complete.
            consumed += part.len();
            wait = until.saturating_duration_since(Instant::now()).as_millis() as u32;
            ensure!(wait > 0, "Quick Sync final chunk deadline");
        };
        if last {
            ensure!(
                self.bitstream.TimeStamp == ticks,
                "Quick Sync output timestamp mismatch"
            );
            ensure!(
                self.bitstream.FrameType as i32 & MFX_FRAMETYPE_B == 0,
                "Quick Sync returned a B-frame"
            );
        }
        // Only the synchronized compressed prefix is read. The driver owns the rest.
        let bytes = std::slice::from_raw_parts(
            self.bytes.as_ptr().cast::<u8>().add(range.start),
            range.len(),
        );
        let result = if index == 0 && last {
            bytes.to_vec()
        } else {
            crate::subframe::pack(bytes, index, last, index == 0 && self.idr.get())?
        };
        if !last {
            self.pending = Some((
                sync,
                ticks,
                index + 1,
                range.start - used,
                used + range.len(),
            ));
            return Ok(result);
        }
        if self
            .input
            .as_ref()
            .is_some_and(|i| i.frame.Data.Locked == 0)
        {
            self.input.as_mut().unwrap()._sample.take();
        }
        Ok(result)
    }
}
fn output_range(
    start: usize,
    length: usize,
    base: usize,
    used: usize,
    capacity: usize,
) -> Result<std::ops::Range<usize>> {
    let end = start.checked_add(length).context("bitstream overflow")?;
    let next = if used == 0 {
        start
    } else {
        base.checked_add(used).context("partial overflow")?
    };
    ensure!(
        (used == 0 || start == base || start == next) && next < end && end <= capacity,
        "invalid Quick Sync output bounds"
    );
    Ok(next..end)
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
impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: closing joins outstanding runtime work before buffers,
        // callbacks, GPU resources, device, loader or DLL can be released.
        unsafe {
            if !self.session.is_null() {
                (self.api.close)(self.session);
            }
            if !self.loader.is_null() {
                (self.api.unload)(self.loader);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn video_formats_preserve_configuration() {
        for codec in crate::config::VideoCodec::ALL {
            let video = crate::config::Video {
                codec,
                ..Default::default()
            };
            let params = Parameters::new(video, 0);
            params.verify(video).unwrap();
            for (hdr, full_chroma) in [(true, false), (false, true), (true, true)] {
                let next = Video {
                    hdr,
                    full_chroma,
                    ..video
                };
                if next.validate().is_ok() {
                    let params = Parameters::new(next, 0);
                    params.verify(next).unwrap();
                    assert!(params.verify(video).is_err());
                    assert_eq!(params.signal.ColourPrimaries, if hdr { 9 } else { 1 });
                }
            }
        }
    }

    use super::*;
    use std::{cell::RefCell, ffi::CStr};
    use windows::Win32::Media::MediaFoundation::MFCreateSample;
    #[derive(Default)]
    struct Trace {
        fail: &'static str,
        device: *mut c_void,
        restarts: usize,
        closed: bool,
        unloaded: bool,
        idr: bool,
        frames: u32,
        mappings: HashMap<usize, usize>,
    }
    thread_local! { static TRACE: RefCell<Trace> = RefCell::default(); }
    fn failing(step: &str) -> bool {
        TRACE.with(|t| t.borrow().fail == step)
    }
    unsafe extern "C" fn load() -> mfxLoader {
        if failing("load") {
            null_mut()
        } else {
            std::ptr::without_provenance_mut(1)
        }
    }
    unsafe extern "C" fn unload(_: mfxLoader) {
        TRACE.with(|t| t.borrow_mut().unloaded = true);
    }
    unsafe extern "C" fn config(_: mfxLoader) -> mfxConfig {
        if failing("config") {
            null_mut()
        } else {
            std::ptr::without_provenance_mut(2)
        }
    }
    unsafe extern "C" fn filter(_: mfxConfig, key: *const u8, value: mfxVariant) -> mfxStatus {
        if failing("filter") {
            return MFX_ERR_UNSUPPORTED;
        }
        let key = CStr::from_ptr(key.cast()).to_str().unwrap();
        match key {
            "mfxHDL" => TRACE.with(|t| t.borrow_mut().device = value.Data.Ptr),
            "DXGIAdapterIndex" => assert_eq!(value.Data.U32, 7),
            "mfxImplDescription.Impl" => assert_eq!(value.Data.U32, MFX_IMPL_TYPE_HARDWARE as u32),
            _ => {}
        }
        MFX_ERR_NONE
    }
    unsafe extern "C" fn create(_: mfxLoader, index: u32, out: *mut mfxSession) -> mfxStatus {
        assert_eq!(index, 0);
        if failing("create") {
            return MFX_ERR_NOT_FOUND;
        }
        *out = if failing("nullsession") {
            null_mut()
        } else {
            std::ptr::without_provenance_mut(3)
        };
        MFX_ERR_NONE
    }
    unsafe extern "C" fn close(_: mfxSession) -> mfxStatus {
        TRACE.with(|t| t.borrow_mut().closed = true);
        MFX_ERR_NONE
    }
    unsafe extern "C" fn device(_: mfxSession, kind: mfxHandleType, out: *mut mfxHDL) -> mfxStatus {
        assert_eq!(kind, MFX_HANDLE_D3D11_DEVICE);
        *out = if failing("device") {
            null_mut()
        } else {
            TRACE.with(|t| t.borrow().device)
        };
        MFX_ERR_NONE
    }
    unsafe extern "C" fn allocator(_: mfxSession, allocator: *mut mfxFrameAllocator) -> mfxStatus {
        assert!((*allocator).Alloc.is_some());
        assert!(!(*allocator).pthis.is_null());
        if failing("allocator") {
            MFX_ERR_UNSUPPORTED
        } else {
            MFX_ERR_NONE
        }
    }
    #[test]
    fn synchronized_parts_do_not_repeat_or_skip_bytes() {
        assert_eq!(output_range(3, 5, 0, 0, 12).unwrap(), 3..8);
        assert_eq!(output_range(3, 9, 3, 5, 12).unwrap(), 8..12);
        assert_eq!(output_range(8, 4, 3, 5, 12).unwrap(), 8..12);
        for (start, len) in [(3, 5), (9, 2), (4, 6), (3, 10), (usize::MAX, 1)] {
            assert!(output_range(start, len, 3, 5, 12).is_err());
        }
    }
    unsafe extern "C" fn query(
        _: mfxSession,
        _: *mut mfxVideoParam,
        answer: *mut mfxVideoParam,
    ) -> mfxStatus {
        let n = (*answer).NumExtParam as usize;
        if n >= 2 {
            let index = if n == 4 { 2 } else { 1 };
            let ext = (*(*answer).ExtParam.add(index)).cast::<mfxExtPartialBitstreamParam>();
            if (*ext).Header.BufferId != MFX_EXTBUFF_PARTIAL_BITSTREAM_PARAM as u32 {
                return MFX_ERR_NONE;
            }
            if (failing("minimal_tiles") && n > 3) || (failing("minimal_only") && n > 2) {
                return MFX_ERR_UNSUPPORTED;
            }
            let mode = (*ext).Granularity;
            if failing("no_partial")
                || (failing("block_only") && mode != BLOCK)
                || (failing("any_only") && mode != ANY)
            {
                return MFX_ERR_UNSUPPORTED;
            }
            if failing("block_only") {
                return MFX_WRN_INCOMPATIBLE_VIDEO_PARAM;
            }
        }
        MFX_ERR_NONE
    }
    unsafe extern "C" fn init(_: mfxSession, _: *mut mfxVideoParam) -> mfxStatus {
        if failing("init") {
            MFX_ERR_UNSUPPORTED
        } else {
            MFX_ERR_NONE
        }
    }
    unsafe extern "C" fn params(_: mfxSession, out: *mut mfxVideoParam) -> mfxStatus {
        if failing("contract") {
            (*out).AsyncDepth = 4;
        }
        if failing("params") {
            MFX_ERR_NOT_INITIALIZED
        } else {
            MFX_ERR_NONE
        }
    }
    unsafe extern "C" fn close_encoder(_: mfxSession) -> mfxStatus {
        TRACE.with(|t| t.borrow_mut().restarts += 1);
        if failing("close_encoder") {
            MFX_ERR_DEVICE_FAILED
        } else {
            MFX_ERR_NONE
        }
    }
    unsafe extern "C" fn reset(_: mfxSession, _: *mut mfxVideoParam) -> mfxStatus {
        if failing("incompatible") || failing("close_encoder") {
            return MFX_ERR_INCOMPATIBLE_VIDEO_PARAM;
        }
        if failing("reset") {
            MFX_ERR_UNSUPPORTED
        } else {
            MFX_ERR_NONE
        }
    }
    unsafe extern "C" fn encode(
        _: mfxSession,
        control: *mut mfxEncodeCtrl,
        frame: *mut mfxFrameSurface1,
        output: *mut mfxBitstream,
        sync: *mut mfxSyncPoint,
    ) -> mfxStatus {
        if failing("encode") {
            return MFX_ERR_DEVICE_FAILED;
        }
        let mut pair = mfxHDLPair::default();
        assert_eq!(
            handle(
                null_mut(),
                (*frame).Data.MemId,
                (&mut pair as *mut mfxHDLPair).cast()
            ),
            MFX_ERR_NONE
        );
        assert!(!pair.first.is_null());
        assert!(pair.second.is_null());
        TRACE.with(|t| {
            let mut t = t.borrow_mut();
            if let Some(previous) = t
                .mappings
                .insert((*frame).Data.MemId as usize, pair.first as usize)
            {
                assert_eq!(
                    previous, pair.first as usize,
                    "one MemId changed its native texture"
                );
            }
        });
        TRACE.with(|t| {
            let mut t = t.borrow_mut();
            t.idr = (*control).FrameType as i32 & MFX_FRAMETYPE_IDR != 0;
            t.frames += 1;
        });
        assert_eq!((*output).Data as usize % 32, 0);
        std::ptr::copy_nonoverlapping([0, 0, 0, 1, 0x65].as_ptr(), (*output).Data, 5);
        (*output).DataLength = if failing("bounds") {
            (*output).MaxLength + 1
        } else {
            5
        };
        (*output).TimeStamp = (*frame).Data.TimeStamp + u64::from(failing("pts"));
        (*output).FrameType = if failing("b") {
            MFX_FRAMETYPE_B as u16
        } else {
            MFX_FRAMETYPE_P as u16
        };
        *sync = if failing("buffered") {
            null_mut()
        } else {
            std::ptr::without_provenance_mut(4)
        };
        MFX_ERR_NONE
    }
    unsafe extern "C" fn sync(_: mfxSession, _: mfxSyncPoint, wait: u32) -> mfxStatus {
        if failing("any_only") && wait == 1 {
            return MFX_WRN_IN_EXECUTION;
        }
        assert!(wait == 2000 || wait == 1999);
        if failing("partial") {
            TRACE.with(|t| t.borrow_mut().fail = "");
            return MFX_ERR_NONE_PARTIAL_OUTPUT;
        }
        if failing("sync") {
            MFX_WRN_IN_EXECUTION
        } else {
            MFX_ERR_NONE
        }
    }
    fn api() -> Api {
        Api {
            load,
            unload,
            config,
            filter,
            create,
            close,
            handle: device,
            allocator,
            query,
            init,
            params,
            close_encoder,
            reset,
            encode,
            sync,
            _library: None,
        }
    }
    #[test]
    fn cbr_reset_preserves_driver_allocation_and_scale() {
        for codec in [VideoCodec::H264, VideoCodec::Av1] {
            let mut p = Parameters::new(
                Video {
                    codec,
                    ..Default::default()
                },
                0,
            );
            unsafe {
                let m = &mut p.raw.__bindgen_anon_1.mfx;
                m.BRCParamMultiplier = 2;
                let opt = &mut m.__bindgen_anon_1.__bindgen_anon_1;
                opt.BufferSizeInKB = 123;
                opt.__bindgen_anon_1.InitialDelayInKB = 88;
                assert_eq!(p.retarget(7_000_001), Some(true));
                assert_eq!(p.retarget(7_000_002), Some(false));
                assert_eq!(p.retarget(200_000_000), None);
                let m = p.raw.__bindgen_anon_1.mfx;
                let opt = m.__bindgen_anon_1.__bindgen_anon_1;
                assert_eq!(m.BRCParamMultiplier, 2);
                assert_eq!(opt.BufferSizeInKB, 123);
                assert_eq!(opt.__bindgen_anon_1.InitialDelayInKB, 88);
                assert_eq!(opt.__bindgen_anon_2.TargetKbps, 3501);
                assert_eq!(opt.__bindgen_anon_3.MaxKbps, 3501);
            }
        }
    }
    #[test]
    fn sdr_ten_bit_uses_p010_without_pq() {
        for codec in [VideoCodec::Av1, VideoCodec::Hevc] {
            let video = Video {
                codec,
                ten_bit: true,
                ..Default::default()
            };
            let params = Parameters::new(video, 0);
            params.verify(video).unwrap();
            assert_eq!(params.signal.TransferCharacteristics, 1);
            let info = unsafe { params.raw.__bindgen_anon_1.mfx.FrameInfo };
            assert_eq!(
                (info.BitDepthLuma, info.BitDepthChroma, info.Shift),
                (10, 10, 1)
            );
            assert_eq!(info.FourCC, MFX_FOURCC_P010 as u32);
        }
    }
    #[test]
    fn incompatible_cbr_reset_reopens_only_the_component() {
        let _runtime = unsafe { crate::windows::Runtime::start().unwrap() };
        let (device, _texture) = crate::encoder_test::texture();
        for codec in [VideoCodec::H264, VideoCodec::Av1] {
            TRACE.with(|t| *t.borrow_mut() = Trace::default());
            let video = Video {
                codec,
                ..Default::default()
            };
            let mut e = unsafe { Encoder::with_api(api(), &device, 7, video, 0, true) }.unwrap();
            let extensions = e.parameters.raw.NumExtParam;
            e.idr.set(false);
            e.order = 55;
            TRACE.with(|t| t.borrow_mut().fail = "incompatible");
            e.set_bitrate(7_000_000).unwrap();
            assert!(e.idr.get());
            assert_eq!(e.order, 0);
            assert_eq!(e.parameters.raw.NumExtParam, extensions);
            assert_eq!(e.video.bitrate, 7_000_000);
            e.set_bitrate(7_000_000).unwrap();
            TRACE.with(|t| {
                assert_eq!(t.borrow().restarts, 1);
                assert!(!t.borrow().closed);
            });
            TRACE.with(|t| t.borrow_mut().fail = "");
            e.set_bitrate(100_000_000).unwrap();
            assert_eq!(TRACE.with(|t| t.borrow().restarts), 2);
            TRACE.with(|t| t.borrow_mut().fail = "close_encoder");
            assert!(e.set_bitrate(9_000_000).is_err());
            assert_eq!(e.video.bitrate, 100_000_000);
        }
    }
    #[test]
    fn av1_recovery_skips_partial_output_negotiation() {
        let _runtime = unsafe { crate::windows::Runtime::start().unwrap() };
        let (device, _texture) = crate::encoder_test::texture();
        TRACE.with(|t| *t.borrow_mut() = Trace::default());
        let video = Video {
            codec: VideoCodec::Av1,
            ..Default::default()
        };
        let mut encoder = unsafe { Encoder::with_api(api(), &device, 7, video, 0, false) }.unwrap();
        assert!(encoder.parameters.probe.is_none());
        assert!(encoder.idr.get());
        encoder.ensure_full(&device).unwrap();
    }
    #[test]
    fn av1_probes_supported_granularity_without_changing_other_codecs() {
        assert_eq!(partial_modes(VideoCodec::Hevc, true), &[SLICE]);
        assert!(partial_modes(VideoCodec::H264, true).is_empty());
        assert!(partial_modes(VideoCodec::Av1, false).is_empty());
        let _runtime = unsafe { crate::windows::Runtime::start().unwrap() };
        let (device, texture) = crate::encoder_test::texture();
        let sample = unsafe { MFCreateSample().unwrap() };
        let video = Video {
            codec: VideoCodec::Av1,
            ..Default::default()
        };
        for (fail, mode) in [
            ("block_only", BLOCK),
            ("any_only", ANY),
            ("no_partial", 0),
            ("minimal_tiles", SLICE),
            ("minimal_only", SLICE),
        ] {
            TRACE.with(|t| {
                *t.borrow_mut() = Trace {
                    fail,
                    ..Default::default()
                }
            });
            let mut e = unsafe { Encoder::with_api(api(), &device, 7, video, 0, true) }.unwrap();
            assert_eq!(
                e.parameters.probe,
                match fail {
                    "no_partial" => None,
                    "minimal_tiles" => Some(Probe::MinimalTiles),
                    "minimal_only" => Some(Probe::Minimal),
                    _ => Some(Probe::Tiles),
                }
            );
            assert_eq!(e.parameters.tile_grid(), (1, 2, 2));
            if mode != 0 {
                assert_eq!(e.parameters.partial.Granularity, mode);
            }
            assert_eq!(
                e.parameters.partial.BlockSize,
                if mode == BLOCK { BLOCK_BYTES } else { 0 }
            );
            let (bytes, _) = e.encode(&sample, &texture, 123456).unwrap();
            assert!(crate::subframe::flags(&bytes).unwrap().is_none());
            if mode != 0 {
                TRACE.with(|t| t.borrow_mut().fail = "incompatible");
                e.set_bitrate(7_000_000).unwrap();
                assert_eq!(e.parameters.partial.Granularity, mode);
            }
        }
    }
    #[test]
    fn quicksync_sends_the_first_slice_before_final_sync() {
        let _runtime = unsafe { crate::windows::Runtime::start().unwrap() };
        let (device, texture) = crate::encoder_test::texture();
        let sample = unsafe { MFCreateSample().unwrap() };
        TRACE.with(|t| {
            *t.borrow_mut() = Trace {
                fail: "partial",
                ..Default::default()
            }
        });
        let video = Video {
            codec: VideoCodec::Hevc,
            ..Default::default()
        };
        let mut encoder = unsafe { Encoder::with_api(api(), &device, 7, video, 0, true) }.unwrap();
        let (head, pts) = encoder.encode(&sample, &texture, 123456).unwrap();
        assert_eq!(pts, 123456);
        assert_eq!(
            crate::subframe::flags(&head).unwrap(),
            Some((0, false, true))
        );
        assert!(encoder.encode(&sample, &texture, 123457).is_err());
        encoder.bytes[0].0[5] = 77;
        encoder.bitstream.DataLength = 6;
        let last = encoder.drain_picture().unwrap().unwrap();
        assert_eq!(
            crate::subframe::flags(&last).unwrap(),
            Some((1, true, false))
        );
        assert_eq!(&last[2..], &[77]);
        assert!(encoder.drain_picture().unwrap().is_none());
    }
    #[test]
    fn quicksync_adapter_filters_encode_controls_and_failure_cleanup() {
        let _runtime = unsafe { crate::windows::Runtime::start().unwrap() };
        let (device, texture) = crate::encoder_test::texture();
        let sample = unsafe { MFCreateSample().unwrap() };
        for fail in [
            "",
            "load",
            "config",
            "filter",
            "create",
            "nullsession",
            "device",
            "allocator",
            "init",
            "contract",
            "params",
        ] {
            TRACE.with(|t| {
                *t.borrow_mut() = Trace {
                    fail,
                    ..Default::default()
                }
            });
            let result = unsafe { Encoder::with_api(api(), &device, 7, Video::default(), 8, true) };
            if fail.is_empty() {
                let mut encoder = result.unwrap();
                assert_eq!(encoder.slice_rows(), 8);
                let second = unsafe {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut desc);
                    let mut second = None;
                    device
                        .CreateTexture2D(&desc, None, Some(&mut second))
                        .unwrap();
                    second.unwrap()
                };
                assert_eq!(
                    encoder.encode(&sample, &texture, 123_456).unwrap(),
                    (vec![0, 0, 0, 1, 0x65], 123_456)
                );
                assert!(TRACE.with(|t| t.borrow().idr));
                encoder.encode(&sample, &second, 123_789).unwrap();
                assert!(!TRACE.with(|t| t.borrow().idr));
                encoder.request_keyframe();
                encoder.encode(&sample, &texture, 124_000).unwrap();
                assert_eq!(TRACE.with(|t| t.borrow().mappings.len()), 2);
                assert!(TRACE.with(|t| t.borrow().idr));
                encoder.set_bitrate(7_000_000).unwrap();
                encoder.set_bitrate(7_000_000).unwrap();
                assert!(encoder.set_bitrate(0).is_err());
                assert!(encoder.encode(&sample, &texture, u64::MAX).is_err());
                for error in ["reset", "encode", "sync", "buffered", "pts", "b", "bounds"] {
                    TRACE.with(|t| t.borrow_mut().fail = error);
                    if error == "reset" {
                        assert!(encoder.set_bitrate(8_000_000).is_err());
                    } else {
                        assert!(
                            encoder.encode(&sample, &texture, 200_000).is_err(),
                            "{error}"
                        );
                    }
                }
                drop(encoder);
            } else {
                assert!(result.is_err(), "{fail}");
            }
            TRACE.with(|t| {
                let t = t.borrow();
                assert_eq!(t.unloaded, fail != "load");
                assert_eq!(
                    t.closed,
                    !matches!(
                        fail,
                        "load" | "config" | "filter" | "create" | "nullsession"
                    )
                );
            });
        }
    }
    #[test]
    fn quicksync_parameters_preserve_visible_size_and_bounded_latency() {
        for fps in [30, 60, 120, 240] {
            for rows in [0, 1, 8] {
                for bitrate in [1_000_000, 20_000_000, 100_000_000] {
                    let video = Video {
                        fps,
                        bitrate,
                        ..Default::default()
                    };
                    let parameters = Parameters::new(video, rows);
                    parameters.verify(video).unwrap();
                    unsafe {
                        let mfx = parameters.raw.__bindgen_anon_1.mfx;
                        assert_eq!(mfx.FrameInfo.__bindgen_anon_1.__bindgen_anon_1.Height, 1088);
                        let options = mfx.__bindgen_anon_1.__bindgen_anon_1;
                        assert!(
                            options.BufferSizeInKB as u64 * mfx.BRCParamMultiplier as u64 * 8000
                                >= (bitrate / fps) as u64
                        );
                    }
                }
            }
        }
        assert!(check(MFX_WRN_DEVICE_BUSY, "busy").is_err());
        assert!(check(MFX_WRN_IN_EXECUTION, "pending").is_err());
    }
    #[test]
    fn quicksync_gpu_allocator_rejects_cpu_mapping_and_invalid_callbacks() {
        let (device, texture) = crate::encoder_test::texture();
        let mut allocator = Allocator {
            device,
            allocations: Mutex::new(HashMap::new()),
        };
        let this = (&mut allocator as *mut Allocator).cast();
        let mut response = mfxFrameAllocResponse::default();
        let mut request = mfxFrameAllocRequest::default();
        unsafe {
            assert_eq!(
                allocate(null_mut(), &mut request, &mut response),
                MFX_ERR_NULL_PTR
            );
            assert_eq!(
                allocate(this, &mut request, &mut response),
                MFX_ERR_UNSUPPORTED
            );
            assert_eq!(lock(this, null_mut(), null_mut()), MFX_ERR_UNSUPPORTED);
            assert_eq!(unlock(this, null_mut(), null_mut()), MFX_ERR_NONE);
            assert_eq!(handle(this, null_mut(), null_mut()), MFX_ERR_NULL_PTR);
            assert_eq!(free(null_mut(), &mut response), MFX_ERR_NULL_PTR);
            assert_eq!(free(this, &mut response), MFX_ERR_INVALID_HANDLE);
            let mut surfaces = vec![Surface { texture }].into_boxed_slice();
            let mut ids: Box<[_]> = surfaces
                .iter_mut()
                .map(|s| (s as *mut Surface).cast::<c_void>())
                .collect();
            response.mids = ids.as_mut_ptr();
            response.NumFrameActual = 1;
            allocator.allocations.lock().unwrap().insert(
                response.mids as usize,
                Allocation {
                    _surfaces: surfaces,
                    ids,
                },
            );
            assert_eq!(free(this, &mut response), MFX_ERR_NONE);
            assert!(response.mids.is_null());
            assert!(allocator.allocations.lock().unwrap().is_empty());
        }
    }
}
