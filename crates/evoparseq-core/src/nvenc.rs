//! NVIDIA's documented NVENC driver ABI, with D3D11 texture registration.
//! No CUDA context, C/C++ helper, CPU pixel upload, or uncompressed-frame copy.
use crate::config::{Video, VideoCodec};
use anyhow::{ensure, Context, Result};
use mini_nvcodec::{guids::*, nvenc_sys::*, nvenc_ver::NvencApiVersion};
use std::{cell::Cell, ffi::c_void, ptr::null_mut};
use windows::{core::Interface, Win32::Graphics::Direct3D11::*};

const VERSION: NvencApiVersion = NvencApiVersion::V13_0;
type Library = libloading::os::windows::Library;
type Create = unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS;
type Maximum = unsafe extern "C" fn(*mut u32) -> NVENCSTATUS;
fn status(code: NVENCSTATUS, step: &str) -> Result<()> {
    if code != NVENCSTATUS::SUCCESS {
        log::warn!(target:crate::diagnostics::TARGET,"nvenc_stage={step} status={}",code.0);
    }
    ensure!(
        code == NVENCSTATUS::SUCCESS,
        "NVENC {step} failed (status={})",
        code.0
    );
    Ok(())
}
/// # Safety
/// Implement only for all-zero-valid ABI types. References, Rust enums and
/// resource-owning wrappers do not meet this contract.
unsafe trait ZeroAbi: Copy {}
macro_rules! zero_abi {
    ($($kind:ty),+ $(,)?) => { $(
        // SAFETY: audited NVENC POD contains only nullable function pointers,
        // transparent integer newtypes, raw pointers, primitives and POD unions.
        unsafe impl ZeroAbi for $kind {}
    )+ };
}
zero_abi!(
    NV_ENCODE_API_FUNCTION_LIST,
    NV_ENC_CONFIG,
    NV_ENC_INITIALIZE_PARAMS,
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS,
    NV_ENC_PRESET_CONFIG,
    NV_ENC_CREATE_BITSTREAM_BUFFER,
    NV_ENC_RECONFIGURE_PARAMS,
    NV_ENC_REGISTER_RESOURCE,
    NV_ENC_MAP_INPUT_RESOURCE,
    NV_ENC_PIC_PARAMS,
    NV_ENC_LOCK_BITSTREAM,
    NV_ENC_CAPS_PARAM
);
fn pod<T: ZeroAbi>() -> T {
    // SAFETY: restricted to the explicitly audited zero-valid ABI types above.
    unsafe { std::mem::zeroed() }
}
struct Api {
    table: NV_ENCODE_API_FUNCTION_LIST,
    _library: Option<Library>,
}
impl Api {
    unsafe fn flush(&self, session: *mut c_void) -> Result<()> {
        let mut eos = NV_ENC_PIC_PARAMS {
            version: VERSION.pic_params_ver(),
            encodePicFlags: NV_ENC_PIC_FLAG_EOS,
            ..pod()
        };
        status(
            (self.table.nvEncEncodePicture.unwrap())(session, &mut eos),
            "flush",
        )
    }
    fn validate(table: &NV_ENCODE_API_FUNCTION_LIST) -> Result<()> {
        ensure!(
            table.nvEncOpenEncodeSessionEx.is_some()
                && table.nvEncGetEncodePresetConfigEx.is_some()
                && table.nvEncInitializeEncoder.is_some()
                && table.nvEncCreateBitstreamBuffer.is_some()
                && table.nvEncDestroyBitstreamBuffer.is_some()
                && table.nvEncEncodePicture.is_some()
                && table.nvEncLockBitstream.is_some()
                && table.nvEncUnlockBitstream.is_some()
                && table.nvEncRegisterResource.is_some()
                && table.nvEncUnregisterResource.is_some()
                && table.nvEncMapInputResource.is_some()
                && table.nvEncUnmapInputResource.is_some()
                && table.nvEncReconfigureEncoder.is_some()
                && table.nvEncDestroyEncoder.is_some(),
            "NVENC driver function table is incomplete"
        );
        Ok(())
    }
    fn load() -> Result<Self> {
        // SAFETY: only the installed System32 driver library is searched. No
        // current-directory/PATH loading, global DLL search changes or private API.
        unsafe {
            let library = Library::load_with_flags("nvEncodeAPI64.dll", 0x800)
                .context("NVIDIA NVENC driver library unavailable in System32")?;
            let maximum = library.get::<Maximum>(b"NvEncodeAPIGetMaxSupportedVersion\0")?;
            let mut max = 0;
            status(maximum(&mut max), "driver_version")?;
            ensure!(
                VERSION.supported_by(max),
                "NVIDIA driver does not support NVENC API 13.0"
            );
            let create = library.get::<Create>(b"NvEncodeAPICreateInstance\0")?;
            let mut table: NV_ENCODE_API_FUNCTION_LIST = pod();
            table.version = VERSION.function_list_ver();
            status(create(&mut table), "create_instance")?;
            Self::validate(&table)?;
            Ok(Self {
                table,
                _library: Some(library),
            })
        }
    }
}

fn surface(
    video: Video,
) -> (
    windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    NV_ENC_BUFFER_FORMAT,
) {
    use windows::Win32::Graphics::Dxgi::Common::*;
    if video.is_10bit() && video.full_chroma {
        (DXGI_FORMAT_R10G10B10A2_UNORM, NV_ENC_BUFFER_FORMAT::ABGR10)
    } else if video.is_10bit() {
        (DXGI_FORMAT_P010, NV_ENC_BUFFER_FORMAT::YUV420_10BIT)
    } else if video.full_chroma {
        (DXGI_FORMAT_AYUV, NV_ENC_BUFFER_FORMAT::AYUV)
    } else {
        (DXGI_FORMAT_NV12, NV_ENC_BUFFER_FORMAT::NV12)
    }
}
fn codec_guid(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
        VideoCodec::Hevc => NV_ENC_CODEC_HEVC_GUID,
        VideoCodec::Av1 => NV_ENC_CODEC_AV1_GUID,
    }
}
fn split_config(config: &mut NV_ENC_CONFIG, codec: VideoCodec) {
    // SAFETY: configuration() selected this codec union member.
    unsafe {
        match codec {
            VideoCodec::Hevc => {
                let h = &mut config.encodeCodecConfig.hevcConfig;
                h.sliceMode = 3;
                h.sliceModeData = 2;
            }
            VideoCodec::Av1 => {
                let a = &mut config.encodeCodecConfig.av1Config;
                a.set_enableCustomTileConfig(0);
                a.numTileColumns = 1;
                a.numTileRows = 2;
            }
            VideoCodec::H264 => {}
        }
    }
}
fn configuration(mut config: NV_ENC_CONFIG, video: Video, rows: u32) -> NV_ENC_CONFIG {
    config.version = VERSION.config_ver();
    config.profileGUID = match video.codec {
        VideoCodec::H264 => NV_ENC_H264_PROFILE_HIGH_GUID,
        VideoCodec::Hevc if video.full_chroma => NV_ENC_HEVC_PROFILE_FREXT_GUID,
        VideoCodec::Hevc if video.is_10bit() => NV_ENC_HEVC_PROFILE_MAIN10_GUID,
        VideoCodec::Hevc => NV_ENC_HEVC_PROFILE_MAIN_GUID,
        VideoCodec::Av1 => NV_ENC_AV1_PROFILE_MAIN_GUID,
    };
    config.gopLength = NVENC_INFINITE_GOPLENGTH;
    config.frameIntervalP = 1; // IPP: zero B-frames.
    config.rcParams.version = VERSION.rc_params_ver();
    config.rcParams.rateControlMode = NV_ENC_PARAMS_RC_MODE::CBR;
    config.rcParams.averageBitRate = video.bitrate;
    config.rcParams.maxBitRate = video.bitrate;
    config.rcParams.vbvBufferSize = video.bitrate.div_ceil(video.fps);
    config.rcParams.vbvInitialDelay = config.rcParams.vbvBufferSize;
    config.rcParams.set_enableLookahead(0);
    config.rcParams.lookaheadDepth = 0;
    config.rcParams.set_enableTemporalAQ(0);
    config.rcParams.set_zeroReorderDelay(1);
    config.rcParams.multiPass = NV_ENC_MULTI_PASS::DISABLED;
    // The preset query and initialization both use codec_guid(video.codec).
    if video.codec == VideoCodec::Av1 {
        let av1 = unsafe { &mut config.encodeCodecConfig.av1Config };
        if video.is_10bit() {
            av1.inputBitDepth = NV_ENC_BIT_DEPTH::DEPTH_10;
            av1.outputBitDepth = NV_ENC_BIT_DEPTH::DEPTH_10;
        }
        av1.set_chromaFormatIDC(if video.full_chroma { 3 } else { 1 });
        av1.idrPeriod = NVENC_INFINITE_GOPLENGTH;
        av1.set_repeatSeqHdr(1);
        av1.tfLevel = NV_ENC_TEMPORAL_FILTER_LEVEL::LEVEL_0;
        av1.colorPrimaries = NV_ENC_VUI_COLOR_PRIMARIES(if video.hdr { 9 } else { 1 });
        av1.transferCharacteristics =
            NV_ENC_VUI_TRANSFER_CHARACTERISTIC(if video.hdr { 16 } else { 1 });
        av1.matrixCoefficients = NV_ENC_VUI_MATRIX_COEFFS(if video.hdr { 9 } else { 1 });
        av1.colorRange = 0;
        return config;
    }
    if video.codec == VideoCodec::Hevc {
        let hevc = unsafe { &mut config.encodeCodecConfig.hevcConfig };
        if video.is_10bit() {
            hevc.inputBitDepth = NV_ENC_BIT_DEPTH::DEPTH_10;
            hevc.outputBitDepth = NV_ENC_BIT_DEPTH::DEPTH_10;
        }
        hevc.set_chromaFormatIDC(if video.full_chroma { 3 } else { 1 });
        if video.evohevc {
            // Fixed IP profile for the compute decoder. Keep HEVC Main
            // on the regular CBR path unless the peer explicitly opts in.
            let rc = &mut config.rcParams;
            rc.rateControlMode = NV_ENC_PARAMS_RC_MODE::CONSTQP;
            rc.averageBitRate = 0;
            rc.maxBitRate = 0;
            rc.vbvBufferSize = 0;
            rc.vbvInitialDelay = 0;
            rc.set_enableAQ(0);
            rc.set_enableMinQP(0);
            rc.set_enableMaxQP(0);
            rc.set_enableInitialRCQP(0);
            rc.constQP.qpIntra = 19;
            rc.constQP.qpInterP = 24;
            rc.constQP.qpInterB = 24;
            hevc.maxNumRefFramesInDPB = 1;
            hevc.sliceMode = 3;
            hevc.sliceModeData = video.height.div_ceil(32);
        }
        hevc.idrPeriod = NVENC_INFINITE_GOPLENGTH;
        hevc.set_repeatSPSPPS(1);
        hevc.tfLevel = NV_ENC_TEMPORAL_FILTER_LEVEL::LEVEL_0;
        let vui = &mut hevc.hevcVUIParameters;
        vui.videoSignalTypePresentFlag = 1;
        vui.videoFormat = NV_ENC_VUI_VIDEO_FORMAT(5);
        vui.videoFullRangeFlag = 0;
        vui.colourDescriptionPresentFlag = 1;
        vui.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES(if video.hdr { 9 } else { 1 });
        vui.transferCharacteristics =
            NV_ENC_VUI_TRANSFER_CHARACTERISTIC(if video.hdr { 16 } else { 1 });
        vui.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS(if video.hdr { 9 } else { 1 });
        return config;
    }
    // SAFETY: the H.264 codec GUID selects this union member throughout.
    let h264 = unsafe { &mut config.encodeCodecConfig.h264Config };
    h264.idrPeriod = NVENC_INFINITE_GOPLENGTH;
    h264.tfLevel = NV_ENC_TEMPORAL_FILTER_LEVEL::LEVEL_0;
    h264.set_repeatSPSPPS(1);
    h264.chromaFormatIDC = 1;
    h264.sliceMode = if rows == 0 { 3 } else { 2 };
    h264.sliceModeData = rows.max(1);
    h264.h264VUIParameters.videoSignalTypePresentFlag = 1;
    h264.h264VUIParameters.videoFormat = NV_ENC_VUI_VIDEO_FORMAT(5);
    h264.h264VUIParameters.videoFullRangeFlag = 0;
    h264.h264VUIParameters.colourDescriptionPresentFlag = 1;
    h264.h264VUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES(1);
    h264.h264VUIParameters.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC(1);
    h264.h264VUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS(1);
    config
}
fn initialization(video: Video, config: &mut NV_ENC_CONFIG) -> NV_ENC_INITIALIZE_PARAMS {
    NV_ENC_INITIALIZE_PARAMS {
        version: VERSION.initialize_params_ver(),
        encodeGUID: codec_guid(video.codec),
        presetGUID: NV_ENC_PRESET_P4_GUID,
        encodeWidth: video.width,
        encodeHeight: video.height,
        darWidth: video.width,
        darHeight: video.height,
        frameRateNum: video.fps,
        frameRateDen: 1,
        enablePTD: 1,
        tuningInfo: NV_ENC_TUNING_INFO::ULTRA_LOW_LATENCY,
        encodeConfig: config,
        ..pod()
    }
}
#[derive(Default)]
struct RecoveryQuality {
    rate: u32,
    last: Option<(std::time::Instant, u64)>,
    unsupported: bool,
}
impl RecoveryQuality {
    // Limit only repeated recovery IDRs. The decoder's Main profile
    // accepts QP through 29. Byte size remains content-dependent.
    fn target(&self, fps: u32, current: u32) -> u32 {
        let Some((at, bytes)) = self.last else {
            return 19;
        };
        if at.elapsed().as_secs() >= 2 || self.rate == 0 || fps == 0 {
            return 19;
        }
        let budget = u64::from(self.rate) / 8 / u64::from(fps);
        if bytes <= budget {
            return current;
        }
        (current + if bytes > budget * 2 { 5 } else { 3 }).min(29)
    }
}
struct Resource {
    handle: NV_ENC_REGISTERED_PTR,
    texture: ID3D11Texture2D,
}
pub(crate) struct Encoder {
    api: Api,
    session: *mut c_void,
    bitstream: NV_ENC_OUTPUT_PTR,
    resources: Vec<Resource>,
    offsets: Vec<u32>,
    whole_output: bool,
    pub(super) phases_us: [u64; 4],
    tail: Option<Vec<u8>>,
    config: Box<NV_ENC_CONFIG>,
    video: Video,
    rows: u32,
    initialized: bool,
    force: Cell<bool>,
    recovery: RecoveryQuality,
    // NVENC binds the original D3D11 device; retain it until encoder destruction.
    _device: ID3D11Device,
}
impl Encoder {
    pub(crate) fn open(device: &ID3D11Device, video: Video, rows: u32) -> Result<Self> {
        Self::with_api(Api::load()?, device, video, rows)
    }
    fn with_api(api: Api, device: &ID3D11Device, video: Video, rows: u32) -> Result<Self> {
        Self::with_precision(api, device, video, rows, None)
    }

    pub(crate) fn open_motion_probe(
        device: &ID3D11Device,
        video: Video,
        precision: Option<NV_ENC_MV_PRECISION>,
    ) -> Result<Self> {
        Self::with_precision(Api::load()?, device, video, 0, precision)
    }

    fn with_precision(
        api: Api,
        device: &ID3D11Device,
        video: Video,
        rows: u32,
        precision: Option<NV_ENC_MV_PRECISION>,
    ) -> Result<Self> {
        ensure!(
            precision.is_none() || (video.evohevc && video.codec == VideoCodec::Hevc),
            "motion probe requires EvoHEVC"
        );
        let video = video.validate()?;
        ensure!(
            rows <= video.height.div_ceil(16),
            "invalid H.264 slice rows"
        );
        Api::validate(&api.table)?;
        let mut this = Self {
            api,
            session: null_mut(),
            bitstream: null_mut(),
            resources: Vec::with_capacity(2),
            offsets: Vec::new(),
            whole_output: false,
            phases_us: [0; 4],
            tail: None,
            config: Box::new(pod()),
            video,
            rows,
            initialized: false,
            force: Cell::new(true),
            recovery: RecoveryQuality {
                rate: video.bitrate,
                ..Default::default()
            },
            _device: device.clone(),
        };
        // SAFETY: table entries were checked, parameter versions match one API
        // vintage, and this owns all returned handles even on partial failure.
        unsafe {
            let mut open = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
                version: VERSION.open_encode_session_ex_params_ver(),
                deviceType: NV_ENC_DEVICE_TYPE::DIRECTX,
                device: device.as_raw(),
                apiVersion: VERSION.nvencapi_version(),
                ..pod()
            };
            status(
                (this.api.table.nvEncOpenEncodeSessionEx.unwrap())(&mut open, &mut this.session),
                "open_session",
            )?;
            ensure!(!this.session.is_null(), "NVENC returned an empty session");
            this.verify_format()?;
            let mut preset: NV_ENC_PRESET_CONFIG = pod();
            preset.version = VERSION.preset_config_ver();
            preset.presetCfg.version = VERSION.config_ver();
            status(
                (this.api.table.nvEncGetEncodePresetConfigEx.unwrap())(
                    this.session,
                    codec_guid(video.codec),
                    NV_ENC_PRESET_P4_GUID,
                    NV_ENC_TUNING_INFO::ULTRA_LOW_LATENCY,
                    &mut preset,
                ),
                "preset",
            )?;
            *this.config = configuration(preset.presetCfg, video, rows);
            if let Some(request) = precision {
                this.config.mvPrecision = request;
            }
            let initialize = this.api.table.nvEncInitializeEncoder.unwrap();
            let original = *this.config;
            if video.codec != VideoCodec::H264 && !video.evohevc {
                split_config(&mut this.config, video.codec);
                let mut init = initialization(video, &mut this.config);
                init.set_reportSliceOffsets(1);
                let result = initialize(this.session, &mut init);
                log::info!(target:crate::diagnostics::TARGET,"nvenc_split_init status={}",result.0);
                if result == NVENCSTATUS::SUCCESS {
                    this.offsets =
                        vec![0; (video.width.div_ceil(16) * video.height.div_ceil(16)) as usize];
                } else {
                    *this.config = original;
                }
            }
            if this.offsets.is_empty() {
                let mut init = initialization(video, &mut this.config);
                status(initialize(this.session, &mut init), "initialize")?;
            }
            this.initialized = true;
            let mut output = NV_ENC_CREATE_BITSTREAM_BUFFER {
                version: VERSION.create_bitstream_buffer_ver(),
                ..pod()
            };
            status(
                (this.api.table.nvEncCreateBitstreamBuffer.unwrap())(this.session, &mut output),
                "create_bitstream",
            )?;
            this.bitstream = output.bitstreamBuffer;
            ensure!(
                !this.bitstream.is_null(),
                "NVENC returned an empty bitstream buffer"
            );
        }
        log::info!(target:crate::diagnostics::TARGET,"encoder_backend=nvenc api=13.0 b_frames=0 lookahead=0 tuning=ultra_low_latency");
        Ok(this)
    }
    unsafe fn verify_format(&self) -> Result<()> {
        use crate::config::EncoderIssue;
        let table = &self.api.table;
        let codec = self.video.codec;
        if let (Some(count), Some(list)) =
            (table.nvEncGetEncodeGUIDCount, table.nvEncGetEncodeGUIDs)
        {
            let mut n = 0;
            if count(self.session, &mut n) == NVENCSTATUS::SUCCESS && (1..=128).contains(&n) {
                let mut codecs = vec![NV_ENC_CODEC_H264_GUID; n as usize];
                let mut written = 0;
                if list(self.session, codecs.as_mut_ptr(), n, &mut written) == NVENCSTATUS::SUCCESS
                    && (1..=n).contains(&written)
                {
                    let supported = codecs[..written as usize].contains(&codec_guid(codec));
                    log::info!(target:crate::diagnostics::TARGET,"nvenc_codec={codec:?} supported={supported}");
                    ensure!(supported, EncoderIssue::Unsupported(codec));
                }
            }
        }
        if codec == VideoCodec::Hevc {
            // One capability query per session. A positive capability is not
            // proof of early delivery. The current lock returns a whole picture.
            let supported = table.nvEncGetEncodeCaps.and_then(|query| {
                let mut param = NV_ENC_CAPS_PARAM {
                    version: VERSION.caps_param_ver(),
                    capsToQuery: NV_ENC_CAPS::SUPPORT_SUBFRAME_READBACK,
                    ..pod()
                };
                let mut value = 0;
                let rc = query(self.session, codec_guid(codec), &mut param, &mut value);
                (rc == NVENCSTATUS::SUCCESS).then_some(value != 0)
            });
            log::info!(target:crate::diagnostics::TARGET,"nvenc_hevc subframe_readback={supported:?} early_output=false lock=picture");
            if self.video.is_10bit() || self.video.full_chroma {
                if let (Some(count), Some(list)) =
                    (table.nvEncGetInputFormatCount, table.nvEncGetInputFormats)
                {
                    let mut n = 0;
                    let guid = codec_guid(codec);
                    if count(self.session, guid, &mut n) == NVENCSTATUS::SUCCESS
                        && (1..=128).contains(&n)
                    {
                        let mut formats = [NV_ENC_BUFFER_FORMAT::NV12; 128];
                        let mut written = 0;
                        if list(self.session, guid, formats.as_mut_ptr(), n, &mut written)
                            == NVENCSTATUS::SUCCESS
                            && (1..=n).contains(&written)
                        {
                            let wanted = surface(self.video).1;
                            let available = formats[..written as usize].contains(&wanted);
                            log::info!(target:crate::diagnostics::TARGET,"nvenc_hevc input_format={} available={available}",wanted.0);
                            ensure!(
                                available,
                                if self.video.full_chroma {
                                    EncoderIssue::Chroma
                                } else if self.video.hdr {
                                    EncoderIssue::HdrFormat
                                } else {
                                    EncoderIssue::TenBit
                                }
                            );
                        }
                    }
                }
            }
        }
        if let Some(query) = table.nvEncGetEncodeCaps {
            for (requested, cap, issue) in [
                (
                    self.video.is_10bit(),
                    NV_ENC_CAPS::SUPPORT_10BIT_ENCODE,
                    if self.video.hdr {
                        EncoderIssue::HdrFormat
                    } else {
                        EncoderIssue::TenBit
                    },
                ),
                (
                    self.video.full_chroma,
                    NV_ENC_CAPS::SUPPORT_YUV444_ENCODE,
                    EncoderIssue::Chroma,
                ),
            ] {
                if !requested {
                    continue;
                }
                let mut p = NV_ENC_CAPS_PARAM {
                    version: VERSION.caps_param_ver(),
                    capsToQuery: cap,
                    ..pod()
                };
                let mut supported = 0;
                let rc = query(self.session, codec_guid(codec), &mut p, &mut supported);
                log::info!(target:crate::diagnostics::TARGET,"nvenc_cap={} status={} value={supported}",cap.0,rc.0);
                ensure!(rc != NVENCSTATUS::SUCCESS || supported != 0, issue);
            }
        }
        Ok(())
    }
    pub(crate) fn drain_picture(&mut self) -> Option<Vec<u8>> {
        self.tail.take()
    }
    pub(crate) fn slice_rows(&self) -> u32 {
        self.rows
    }
    // NVENC has already completed the bitstream at lock. Preserve the
    // configured offsets buffer but hand the transport the entire picture.
    pub(crate) fn ensure_full(&mut self) {
        self.whole_output = true;
    }
    pub(crate) fn request_keyframe(&self) {
        self.force.set(true);
    }
    pub(crate) fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        if self.video.evohevc {
            self.recovery.rate = bitrate;
            return Ok(());
        }
        if bitrate == self.video.bitrate {
            return Ok(());
        }
        let video = Video {
            bitrate,
            ..self.video
        }
        .validate()?;
        let mut config = configuration(*self.config, video, self.rows);
        status(self.reconfigure(video, &mut config), "bitrate_update")?;
        *self.config = config;
        self.video = video;
        Ok(())
    }
    fn reconfigure(&mut self, video: Video, config: &mut NV_ENC_CONFIG) -> NVENCSTATUS {
        let mut params = NV_ENC_RECONFIGURE_PARAMS {
            version: VERSION.reconfigure_params_ver(),
            reInitEncodeParams: initialization(video, config),
            ..pod()
        };
        params
            .reInitEncodeParams
            .set_reportSliceOffsets(u32::from(!self.offsets.is_empty()));
        // SAFETY: the previous bitstream has been unlocked and its input
        // unmapped. The configuration remains live throughout this call.
        unsafe { (self.api.table.nvEncReconfigureEncoder.unwrap())(self.session, &mut params) }
    }
    fn recovery_quality(&mut self) {
        if !self.video.evohevc || self.recovery.unsupported || !self.force.get() {
            return;
        }
        let mut config = *self.config;
        let qp = self
            .recovery
            .target(self.video.fps, config.rcParams.constQP.qpIntra);
        if qp == config.rcParams.constQP.qpIntra {
            return;
        }
        config.rcParams.constQP.qpIntra = qp;
        let rc = self.reconfigure(self.video, &mut config);
        if rc == NVENCSTATUS::SUCCESS {
            *self.config = config;
        } else {
            self.recovery.unsupported = true;
        }
        log::info!(target:crate::diagnostics::TARGET,"nvenc_recovery requested_intra_qp={qp} status={} rate={}",rc.0,self.recovery.rate);
    }
    pub(crate) fn encode(
        &mut self,
        texture: &ID3D11Texture2D,
        timestamp: u64,
    ) -> Result<(Vec<u8>, u64)> {
        self.recovery_quality();
        // SAFETY: GPU samples belong to the same device as this session. They
        // are held by the caller until blocking bitstream completion and unmap.
        unsafe {
            let start = std::time::Instant::now();
            let handle = if let Some(resource) = self
                .resources
                .iter()
                .find(|r| r.texture.as_raw() == texture.as_raw())
            {
                resource.handle
            } else {
                ensure!(
                    self.resources.len() < 2,
                    "NVENC input texture pool exceeded"
                );
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                ensure!(
                    desc.Width == self.video.width
                        && desc.Height == self.video.height
                        && desc.Format == surface(self.video).0
                        && desc.MipLevels == 1
                        && desc.ArraySize == 1
                        && desc.SampleDesc.Count == 1,
                    "NVENC requires a single matching encoder texture"
                );
                let mut register = NV_ENC_REGISTER_RESOURCE {
                    version: VERSION.register_resource_ver(),
                    resourceType: NV_ENC_INPUT_RESOURCE_TYPE::DIRECTX,
                    resourceToRegister: texture.as_raw(),
                    width: self.video.width,
                    height: self.video.height,
                    bufferFormat: surface(self.video).1,
                    bufferUsage: NV_ENC_BUFFER_USAGE::INPUT_IMAGE,
                    ..pod()
                };
                status(
                    (self.api.table.nvEncRegisterResource.unwrap())(self.session, &mut register),
                    "register_texture",
                )?;
                ensure!(
                    !register.registeredResource.is_null(),
                    "NVENC returned an empty texture registration"
                );
                self.resources.push(Resource {
                    handle: register.registeredResource,
                    texture: texture.clone(),
                });
                register.registeredResource
            };
            let mut map = NV_ENC_MAP_INPUT_RESOURCE {
                version: VERSION.map_input_resource_ver(),
                registeredResource: handle,
                ..pod()
            };
            status(
                (self.api.table.nvEncMapInputResource.unwrap())(self.session, &mut map),
                "map_texture",
            )?;
            let mapped = Mapped {
                api: &self.api,
                session: self.session,
                handle: map.mappedResource,
                output: self.bitstream,
                pending: Cell::new(false),
            };
            ensure!(
                !mapped.handle.is_null() && map.mappedBufferFmt == surface(self.video).1,
                "NVENC returned an invalid mapped texture"
            );
            let mut picture = NV_ENC_PIC_PARAMS {
                version: VERSION.pic_params_ver(),
                inputWidth: self.video.width,
                inputHeight: self.video.height,
                inputTimeStamp: timestamp,
                inputDuration: self.video.duration_100ns() as u64,
                inputBuffer: mapped.handle,
                outputBitstream: self.bitstream,
                bufferFmt: surface(self.video).1,
                pictureStruct: NV_ENC_PIC_STRUCT::FRAME,
                encodePicFlags: if self.force.replace(false) {
                    NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS
                } else {
                    0
                },
                ..pod()
            };
            let mapped_at = std::time::Instant::now();
            let encoded = (self.api.table.nvEncEncodePicture.unwrap())(self.session, &mut picture);
            mapped.pending.set(
                encoded == NVENCSTATUS::SUCCESS || encoded == NVENCSTATUS::ERR_NEED_MORE_INPUT,
            );
            status(encoded, "encode_picture")?;
            let submitted = std::time::Instant::now();
            let mut locked = NV_ENC_LOCK_BITSTREAM {
                sliceOffsets: if self.offsets.is_empty() {
                    null_mut()
                } else {
                    self.offsets[1] = 0;
                    self.offsets.as_mut_ptr()
                },
                version: VERSION.lock_bitstream_ver(),
                outputBitstream: self.bitstream,
                ..pod()
            };
            status(
                (self.api.table.nvEncLockBitstream.unwrap())(self.session, &mut locked),
                "lock_bitstream",
            )?;
            let ready = std::time::Instant::now();
            mapped.pending.set(false);
            let lock = Locked {
                api: &self.api,
                session: self.session,
                handle: self.bitstream,
            };
            ensure!(
                !locked.bitstreamBufferPtr.is_null()
                    && locked.bitstreamSizeInBytes > 0
                    && locked.bitstreamSizeInBytes as usize <= crate::protocol::MAX_FRAME,
                "NVENC returned invalid compressed output"
            );
            ensure!(
                locked.outputTimeStamp == timestamp,
                "NVENC output timestamp mismatch"
            );
            ensure!(
                locked.pictureType != NV_ENC_PIC_TYPE::B
                    && locked.pictureType != NV_ENC_PIC_TYPE::BI,
                "NVENC returned a reordered B-frame"
            );
            if self.video.evohevc && locked.pictureType == NV_ENC_PIC_TYPE::IDR {
                self.recovery.last = Some((
                    std::time::Instant::now(),
                    u64::from(locked.bitstreamSizeInBytes),
                ));
            }
            let data = std::slice::from_raw_parts(
                locked.bitstreamBufferPtr.cast::<u8>(),
                locked.bitstreamSizeInBytes as usize,
            );
            // Synchronous offsets are transport boundaries only. Do not poll
            // the device or retain a pointer after unlocking the bitstream.
            let bytes = if !self.whole_output && locked.numSlices == 2 && self.offsets.len() > 1 {
                let (head, tail) = crate::subframe::split_completed(
                    data,
                    self.offsets[1] as usize,
                    locked.pictureType == NV_ENC_PIC_TYPE::IDR
                        || picture.encodePicFlags & NV_ENC_PIC_FLAG_FORCEIDR != 0,
                )?;
                self.tail = tail;
                head
            } else {
                data.to_vec()
            };
            lock.release()?;
            mapped.release()?;
            self.phases_us = [
                mapped_at - start,
                submitted - mapped_at,
                ready - submitted,
                ready.elapsed(),
            ]
            .map(|d| d.as_micros() as u64);
            Ok((bytes, timestamp / 10))
        }
    }
}
struct Mapped<'a> {
    api: &'a Api,
    session: *mut c_void,
    handle: NV_ENC_INPUT_PTR,
    output: NV_ENC_OUTPUT_PTR,
    pending: Cell<bool>,
}
impl Mapped<'_> {
    fn release(mut self) -> Result<()> {
        unsafe {
            status(
                (self.api.table.nvEncUnmapInputResource.unwrap())(self.session, self.handle),
                "unmap_texture",
            )?;
        }
        self.handle = null_mut();
        Ok(())
    }
}
impl Drop for Mapped<'_> {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                // Flush outstanding work before releasing submitted input after
                // a failed lock or an unexpected delayed-output result.
                if self.pending.get() {
                    if self.api.flush(self.session).is_err() {
                        log::warn!(target:crate::diagnostics::TARGET,"nvenc_cleanup_flush=failed");
                    }
                    let mut output = NV_ENC_LOCK_BITSTREAM {
                        version: VERSION.lock_bitstream_ver(),
                        outputBitstream: self.output,
                        ..pod()
                    };
                    if (self.api.table.nvEncLockBitstream.unwrap())(self.session, &mut output)
                        == NVENCSTATUS::SUCCESS
                    {
                        let _ = (self.api.table.nvEncUnlockBitstream.unwrap())(
                            self.session,
                            self.output,
                        );
                    }
                }
                let _ =
                    (self.api.table.nvEncUnmapInputResource.unwrap())(self.session, self.handle);
            }
        }
    }
}
struct Locked<'a> {
    api: &'a Api,
    session: *mut c_void,
    handle: NV_ENC_OUTPUT_PTR,
}
impl Locked<'_> {
    fn release(mut self) -> Result<()> {
        unsafe {
            status(
                (self.api.table.nvEncUnlockBitstream.unwrap())(self.session, self.handle),
                "unlock_bitstream",
            )?;
        }
        self.handle = null_mut();
        Ok(())
    }
}
impl Drop for Locked<'_> {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = (self.api.table.nvEncUnlockBitstream.unwrap())(self.session, self.handle);
            }
        }
    }
}
impl Drop for Encoder {
    fn drop(&mut self) {
        if self.session.is_null() {
            return;
        }
        // SAFETY: no frame is in flight after synchronous completion. Resource
        // registrations/buffer/session are released before their DLL and device.
        unsafe {
            if self.initialized && self.api.flush(self.session).is_err() {
                log::warn!(target:crate::diagnostics::TARGET,"nvenc_cleanup_flush=failed");
            }
            for resource in &self.resources {
                let _ = (self.api.table.nvEncUnregisterResource.unwrap())(
                    self.session,
                    resource.handle,
                );
            }
            if !self.bitstream.is_null() {
                let _ = (self.api.table.nvEncDestroyBitstreamBuffer.unwrap())(
                    self.session,
                    self.bitstream,
                );
            }
            let _ = (self.api.table.nvEncDestroyEncoder.unwrap())(self.session);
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
            let mut config = configuration(pod(), video, 0);
            assert_eq!(
                initialization(video, &mut config).encodeGUID,
                codec_guid(codec)
            );
            split_config(&mut config, codec);
            unsafe {
                match codec {
                    VideoCodec::Av1 => {
                        assert_eq!(config.encodeCodecConfig.av1Config.numTileRows, 2)
                    }
                    VideoCodec::Hevc => {
                        assert_eq!(config.encodeCodecConfig.hevcConfig.sliceModeData, 2)
                    }
                    VideoCodec::H264 => {}
                }
            }
            assert_eq!(config.frameIntervalP, 1);
            assert_eq!(config.rcParams.lookaheadDepth, 0);
            assert_eq!(surface(video).0, DXGI_FORMAT_NV12);
            if codec != VideoCodec::H264 {
                let hdr = Video { hdr: true, ..video };
                let config = configuration(pod(), hdr, 0);
                assert_eq!(surface(hdr).0, DXGI_FORMAT_P010);
                assert_eq!(
                    surface(Video {
                        ten_bit: true,
                        ..video
                    })
                    .0,
                    DXGI_FORMAT_P010
                );
                unsafe {
                    if codec == VideoCodec::Hevc {
                        assert_eq!(
                            config.encodeCodecConfig.hevcConfig.inputBitDepth,
                            NV_ENC_BIT_DEPTH::DEPTH_10
                        );
                    } else {
                        assert_eq!(
                            config.encodeCodecConfig.av1Config.outputBitDepth,
                            NV_ENC_BIT_DEPTH::DEPTH_10
                        );
                    }
                }
            }
            if codec == VideoCodec::Hevc {
                let full = Video {
                    full_chroma: true,
                    ..video
                };
                assert_eq!(surface(full).0, DXGI_FORMAT_AYUV);
                for hdr in [false, true] {
                    let deep = Video {
                        hdr,
                        ten_bit: !hdr,
                        ..full
                    };
                    deep.validate().unwrap();
                    assert_eq!(surface(deep).0, DXGI_FORMAT_R10G10B10A2_UNORM);
                    assert_eq!(
                        configuration(pod(), deep, 0).profileGUID,
                        NV_ENC_HEVC_PROFILE_FREXT_GUID
                    );
                }
                assert_eq!(
                    configuration(pod(), full, 0).profileGUID,
                    NV_ENC_HEVC_PROFILE_FREXT_GUID
                );
            }
        }
    }

    use super::*;
    use std::{cell::RefCell, ptr::without_provenance_mut};
    use windows::Win32::{
        Foundation::HMODULE,
        Graphics::{Direct3D::*, Dxgi::Common::*},
    };
    #[derive(Default)]
    struct Trace {
        calls: Vec<&'static str>,
        fail: Option<&'static str>,
        timestamp: u64,
        flags: Vec<u32>,
        malformed: u8,
        compute: bool,
    }
    thread_local! { static TRACE: RefCell<Trace> = RefCell::new(Trace::default()); }
    fn call(name: &'static str) -> NVENCSTATUS {
        TRACE.with(|trace| {
            let mut trace = trace.borrow_mut();
            trace.calls.push(name);
            if trace.fail == Some(name) {
                NVENCSTATUS::ERR_GENERIC
            } else {
                NVENCSTATUS::SUCCESS
            }
        })
    }
    unsafe extern "C" fn open(
        params: *mut NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS,
        out: *mut *mut c_void,
    ) -> NVENCSTATUS {
        assert_eq!((*params).deviceType, NV_ENC_DEVICE_TYPE::DIRECTX);
        assert_eq!((*params).apiVersion, VERSION.nvencapi_version());
        assert!(!(*params).device.is_null());
        *out = without_provenance_mut(1);
        call("open")
    }
    unsafe extern "C" fn preset(
        _: *mut c_void,
        codec: GUID,
        _: GUID,
        tuning: NV_ENC_TUNING_INFO,
        out: *mut NV_ENC_PRESET_CONFIG,
    ) -> NVENCSTATUS {
        assert_eq!(
            codec,
            if TRACE.with(|t| t.borrow().malformed == 5 || t.borrow().compute) {
                NV_ENC_CODEC_HEVC_GUID
            } else {
                NV_ENC_CODEC_H264_GUID
            }
        );
        assert_eq!(tuning, NV_ENC_TUNING_INFO::ULTRA_LOW_LATENCY);
        assert_eq!((*out).version, VERSION.preset_config_ver());
        (*out).presetCfg = pod();
        call("preset")
    }
    unsafe extern "C" fn init(
        _: *mut c_void,
        params: *mut NV_ENC_INITIALIZE_PARAMS,
    ) -> NVENCSTATUS {
        assert_eq!((*params).enableEncodeAsync, 0);
        assert_eq!((*params).enablePTD, 1);
        let config = &*(*params).encodeConfig;
        assert_eq!(config.frameIntervalP, 1);
        if (*params).encodeGUID == NV_ENC_CODEC_HEVC_GUID {
            assert_eq!(config.profileGUID, NV_ENC_HEVC_PROFILE_MAIN_GUID);
            assert_eq!(
                (*params).reportSliceOffsets(),
                u32::from(!TRACE.with(|t| t.borrow().compute))
            );
        } else {
            assert_eq!(config.profileGUID, NV_ENC_H264_PROFILE_HIGH_GUID);
        }
        assert_eq!(config.rcParams.enableLookahead(), 0);
        assert_eq!(config.rcParams.multiPass, NV_ENC_MULTI_PASS::DISABLED);
        call("init")
    }
    unsafe extern "C" fn buffer(
        _: *mut c_void,
        out: *mut NV_ENC_CREATE_BITSTREAM_BUFFER,
    ) -> NVENCSTATUS {
        (*out).bitstreamBuffer = without_provenance_mut(2);
        call("buffer")
    }
    unsafe extern "C" fn destroy_buffer(_: *mut c_void, _: NV_ENC_OUTPUT_PTR) -> NVENCSTATUS {
        call("destroy_buffer")
    }
    unsafe extern "C" fn register(
        _: *mut c_void,
        out: *mut NV_ENC_REGISTER_RESOURCE,
    ) -> NVENCSTATUS {
        assert_eq!((*out).resourceType, NV_ENC_INPUT_RESOURCE_TYPE::DIRECTX);
        assert_eq!((*out).bufferFormat, NV_ENC_BUFFER_FORMAT::NV12);
        assert_eq!((*out).pitch, 0);
        (*out).registeredResource = without_provenance_mut(4);
        call("register")
    }
    unsafe extern "C" fn unregister(_: *mut c_void, _: NV_ENC_REGISTERED_PTR) -> NVENCSTATUS {
        call("unregister")
    }
    unsafe extern "C" fn map(_: *mut c_void, out: *mut NV_ENC_MAP_INPUT_RESOURCE) -> NVENCSTATUS {
        (*out).mappedResource = without_provenance_mut(3);
        (*out).mappedBufferFmt = NV_ENC_BUFFER_FORMAT::NV12;
        call("map")
    }
    unsafe extern "C" fn unmap(_: *mut c_void, _: NV_ENC_INPUT_PTR) -> NVENCSTATUS {
        call("unmap")
    }
    unsafe extern "C" fn encode(_: *mut c_void, params: *mut NV_ENC_PIC_PARAMS) -> NVENCSTATUS {
        if (*params).encodePicFlags & NV_ENC_PIC_FLAG_EOS != 0 {
            return call("flush");
        }
        TRACE.with(|trace| {
            let mut trace = trace.borrow_mut();
            trace.timestamp = (*params).inputTimeStamp;
            trace.flags.push((*params).encodePicFlags);
        });
        call("encode")
    }
    static BYTES: [u8; 5] = [0, 0, 0, 1, 0x65];
    unsafe extern "C" fn lock(_: *mut c_void, out: *mut NV_ENC_LOCK_BITSTREAM) -> NVENCSTATUS {
        assert_eq!((*out).doNotWait(), 0);
        (*out).bitstreamBufferPtr = BYTES.as_ptr().cast_mut().cast();
        (*out).bitstreamSizeInBytes = BYTES.len() as u32;
        (*out).pictureType = NV_ENC_PIC_TYPE::IDR;
        TRACE.with(|trace| {
            let trace = trace.borrow();
            (*out).outputTimeStamp = trace.timestamp;
            match trace.malformed {
                1 => (*out).bitstreamBufferPtr = null_mut(),
                2 => (*out).bitstreamSizeInBytes = (crate::protocol::MAX_FRAME + 1) as u32,
                3 => (*out).outputTimeStamp += 1,
                4 => (*out).pictureType = NV_ENC_PIC_TYPE::B,
                5 => {
                    (*out).numSlices = 2;
                    *(*out).sliceOffsets.add(1) = 3;
                }
                _ => {}
            }
        });
        call("lock")
    }
    unsafe extern "C" fn unlock(_: *mut c_void, _: NV_ENC_OUTPUT_PTR) -> NVENCSTATUS {
        call("unlock")
    }
    unsafe extern "C" fn reconfigure(
        _: *mut c_void,
        params: *mut NV_ENC_RECONFIGURE_PARAMS,
    ) -> NVENCSTATUS {
        assert_eq!((*params).version, VERSION.reconfigure_params_ver());
        call("reconfigure")
    }
    unsafe extern "C" fn destroy(_: *mut c_void) -> NVENCSTATUS {
        call("destroy")
    }
    fn api() -> Api {
        Api {
            table: NV_ENCODE_API_FUNCTION_LIST {
                nvEncOpenEncodeSessionEx: Some(open),
                nvEncGetEncodePresetConfigEx: Some(preset),
                nvEncInitializeEncoder: Some(init),
                nvEncCreateBitstreamBuffer: Some(buffer),
                nvEncDestroyBitstreamBuffer: Some(destroy_buffer),
                nvEncEncodePicture: Some(encode),
                nvEncLockBitstream: Some(lock),
                nvEncUnlockBitstream: Some(unlock),
                nvEncRegisterResource: Some(register),
                nvEncUnregisterResource: Some(unregister),
                nvEncMapInputResource: Some(map),
                nvEncUnmapInputResource: Some(unmap),
                nvEncReconfigureEncoder: Some(reconfigure),
                nvEncDestroyEncoder: Some(destroy),
                ..pod()
            },
            _library: None,
        }
    }
    fn device() -> ID3D11Device {
        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
        }
        device.unwrap()
    }
    fn texture(device: &ID3D11Device) -> ID3D11Texture2D {
        let video = Video::default();
        let mut texture = None;
        unsafe {
            device
                .CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: video.width,
                        Height: video.height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_NV12,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        ..Default::default()
                    },
                    None,
                    Some(&mut texture),
                )
                .unwrap();
        }
        texture.unwrap()
    }
    fn reset(fail: Option<&'static str>) {
        TRACE.with(|trace| {
            *trace.borrow_mut() = Trace {
                fail,
                ..Default::default()
            }
        });
    }
    fn calls() -> Vec<&'static str> {
        TRACE.with(|trace| trace.borrow().calls.clone())
    }
    #[test]
    fn motion_probe_only_overrides_evohevc_precision() {
        use NV_ENC_MV_PRECISION as Mv;
        let d = device();
        let video = Video {
            codec: VideoCodec::Hevc,
            evohevc: true,
            ..Video::default()
        };
        for request in [
            None,
            Some(Mv::QUARTER_PEL),
            Some(Mv::HALF_PEL),
            Some(Mv::FULL_PEL),
        ] {
            reset(None);
            TRACE.with(|t| t.borrow_mut().compute = true);
            let enc = Encoder::with_precision(api(), &d, video, 0, request).unwrap();
            assert_eq!(enc.config.mvPrecision, request.unwrap_or(Mv::DEFAULT));
            assert_eq!(enc.config.frameIntervalP, 1);
            assert_eq!(
                enc.config.rcParams.rateControlMode,
                NV_ENC_PARAMS_RC_MODE::CONSTQP
            );
        }
        assert!(
            Encoder::with_precision(api(), &d, Video::default(), 0, Some(Mv::FULL_PEL)).is_err()
        );
    }

    #[test]
    fn compute_hevc_has_one_reference_and_one_slice_per_ctu_row() {
        for (width, height, rows) in [(1280, 720, 23), (1920, 1080, 34)] {
            let video = Video {
                codec: VideoCodec::Hevc,
                evohevc: true,
                width,
                height,
                ..Video::default()
            };
            let cfg = configuration(pod(), video, 0);
            assert_eq!(cfg.rcParams.rateControlMode, NV_ENC_PARAMS_RC_MODE::CONSTQP);
            assert_eq!(cfg.rcParams.constQP.qpInterP, 24);
            assert_eq!(cfg.rcParams.constQP.qpIntra, 19);
            // SAFETY: configuration selected HEVC Main.
            let h = unsafe { cfg.encodeCodecConfig.hevcConfig };
            assert_eq!(
                (h.maxNumRefFramesInDPB, h.sliceMode, h.sliceModeData),
                (1, 3, rows)
            );
            let original = configuration(
                pod(),
                Video {
                    evohevc: false,
                    ..video
                },
                0,
            );
            assert_eq!(
                original.rcParams.rateControlMode,
                NV_ENC_PARAMS_RC_MODE::CBR
            );
        }
    }
    #[test]
    fn nvenc_config_versions_zero_b_frames_and_one_frame_vbv_are_explicit() {
        for fps in [30, 60, 120, 240] {
            for rows in [0, 1, 8] {
                let video = Video {
                    fps,
                    ..Default::default()
                };
                let mut config = configuration(pod(), video, rows);
                let init = initialization(video, &mut config);
                assert_eq!(config.rcParams.vbvBufferSize, video.bitrate.div_ceil(fps));
                assert_eq!(config.rcParams.zeroReorderDelay(), 1);
                assert_eq!(config.rcParams.enableTemporalAQ(), 0);
                assert_eq!(init.frameRateNum, fps);
                assert_eq!(init.version, VERSION.initialize_params_ver());
                let h264 = unsafe { config.encodeCodecConfig.h264Config };
                assert_eq!(h264.sliceMode, if rows == 0 { 3 } else { 2 });
                assert_eq!(h264.sliceModeData, rows.max(1));
                assert_eq!(h264.tfLevel, NV_ENC_TEMPORAL_FILTER_LEVEL::LEVEL_0);
                assert_eq!(h264.h264VUIParameters.colourMatrix.0, 1);
                assert_eq!(h264.h264VUIParameters.videoFullRangeFlag, 0);
            }
        }
        assert!(status(NVENCSTATUS(12345), "unknown").is_err());
        assert!(Api::validate(&pod()).is_err());
        let mut incomplete = api();
        incomplete.table.nvEncLockBitstream = None;
        assert!(Api::validate(&incomplete.table).is_err());
    }
    #[test]
    fn missing_codec_is_rejected_before_preset_query() {
        unsafe extern "C" fn count(_: *mut c_void, n: *mut u32) -> NVENCSTATUS {
            *n = 1;
            NVENCSTATUS::SUCCESS
        }
        unsafe extern "C" fn list(
            _: *mut c_void,
            g: *mut GUID,
            _: u32,
            n: *mut u32,
        ) -> NVENCSTATUS {
            *n = 1;
            *g = NV_ENC_CODEC_H264_GUID;
            NVENCSTATUS::SUCCESS
        }
        reset(None);
        let mut a = api();
        a.table.nvEncGetEncodeGUIDCount = Some(count);
        a.table.nvEncGetEncodeGUIDs = Some(list);
        let video = Video {
            codec: VideoCodec::Av1,
            ..Default::default()
        };
        let Some(error) = Encoder::with_api(a, &device(), video, 0).err() else {
            panic!("missing AV1 must be reported")
        };
        assert_eq!(
            error.downcast_ref::<crate::config::EncoderIssue>(),
            Some(&crate::config::EncoderIssue::Unsupported(video.codec))
        );
        assert!(!calls().contains(&"preset"));
    }
    #[test]
    fn hevc_caps_do_not_imply_early_output_or_input_support() {
        unsafe extern "C" fn count(_: *mut c_void, _: GUID, n: *mut u32) -> NVENCSTATUS {
            *n = 1;
            call("formats")
        }
        unsafe extern "C" fn formats(
            _: *mut c_void,
            _: GUID,
            list: *mut NV_ENC_BUFFER_FORMAT,
            _: u32,
            n: *mut u32,
        ) -> NVENCSTATUS {
            *n = 1;
            *list = NV_ENC_BUFFER_FORMAT::NV12;
            call("list")
        }
        unsafe extern "C" fn caps(
            _: *mut c_void,
            _: GUID,
            p: *mut NV_ENC_CAPS_PARAM,
            v: *mut i32,
        ) -> NVENCSTATUS {
            *v = 1;
            if (*p).capsToQuery == NV_ENC_CAPS::SUPPORT_SUBFRAME_READBACK {
                call("early")
            } else {
                call("format_cap")
            }
        }
        let d = device();
        use crate::config::EncoderIssue;
        for (hdr, ten_bit, full_chroma, issue) in [
            (true, true, false, EncoderIssue::HdrFormat),
            (false, true, false, EncoderIssue::TenBit),
            (false, false, true, EncoderIssue::Chroma),
        ] {
            reset(None);
            let mut a = api();
            a.table.nvEncGetEncodeCaps = Some(caps);
            a.table.nvEncGetInputFormatCount = Some(count);
            a.table.nvEncGetInputFormats = Some(formats);
            let video = Video {
                codec: VideoCodec::Hevc,
                hdr,
                ten_bit,
                full_chroma,
                ..Default::default()
            };
            let result = Encoder::with_api(a, &d, video, 0);
            let Err(error) = result else {
                panic!("unsupported input was accepted")
            };
            assert_eq!(error.downcast_ref::<EncoderIssue>(), Some(&issue));
            assert!(calls().contains(&"early"));
            assert!(!calls().contains(&"init"));
        }
    }
    #[test]
    fn reports_completed_split_without_reusing_driver_memory() {
        reset(None);
        TRACE.with(|t| t.borrow_mut().malformed = 5);
        let device = device();
        let texture = texture(&device);
        let mut encoder = Encoder::with_api(
            api(),
            &device,
            Video {
                codec: VideoCodec::Hevc,
                ..Default::default()
            },
            0,
        )
        .unwrap();
        let (head, _) = encoder.encode(&texture, 12340).unwrap();
        let tail = encoder.drain_picture().unwrap();
        assert_eq!([&head[2..], &tail[2..]].concat(), BYTES);
        assert!(crate::subframe::completed_split(&tail));
        encoder.ensure_full();
        let (whole, _) = encoder.encode(&texture, 12340).unwrap();
        assert_eq!(whole, BYTES);
        assert!(encoder.drain_picture().is_none());
        encoder.request_keyframe();
        let (whole, _) = encoder.encode(&texture, 12340).unwrap();
        assert_eq!(whole, BYTES);
        assert!(encoder.drain_picture().is_none());
    }
    #[test]
    fn repeated_recovery_limits_intra_only_and_handles_driver_rejection() {
        use std::time::{Duration, Instant};
        for fail in [None, Some("reconfigure")] {
            reset(fail);
            TRACE.with(|t| t.borrow_mut().compute = true);
            let d = device();
            let video = Video {
                codec: VideoCodec::Hevc,
                evohevc: true,
                ..Video::default()
            };
            let mut enc = Encoder::with_api(api(), &d, video, 0).unwrap();
            enc.set_bitrate(48_000_000).unwrap();
            let tex = texture(&d);
            enc.encode(&tex, 1000).unwrap();
            assert!(enc.recovery.last.is_some());
            enc.recovery.last = Some((Instant::now(), 300000));
            enc.request_keyframe();
            enc.encode(&tex, 2000).unwrap();
            assert_eq!(enc.config.rcParams.constQP.qpInterP, 24);
            assert_eq!(
                enc.config.rcParams.constQP.qpIntra,
                if fail.is_some() { 19 } else { 24 }
            );
            assert_eq!(enc.recovery.unsupported, fail.is_some());
            enc.recovery.last = Some((Instant::now(), 150000));
            assert_eq!(enc.recovery.target(0, 28), 19);
            assert_eq!(enc.recovery.target(60, 28), 29);
            assert_eq!(enc.recovery.target(60, 19), 22);
            enc.recovery.last = Some((Instant::now() - Duration::from_secs(3), 300000));
            enc.request_keyframe();
            enc.encode(&tex, 3000).unwrap();
            assert_eq!(enc.config.rcParams.constQP.qpIntra, 19);
            assert_eq!(
                calls().iter().filter(|v| **v == "reconfigure").count(),
                if fail.is_some() { 1 } else { 2 }
            );
        }
    }
    #[test]
    fn nvenc_d3d11_registration_timestamps_keyframes_bitrate_and_cleanup() {
        reset(None);
        let device = device();
        let texture = texture(&device);
        let mut encoder = Encoder::with_api(api(), &device, Video::default(), 8).unwrap();
        assert_eq!(encoder.slice_rows(), 8);
        assert_eq!(
            encoder.encode(&texture, 1000).unwrap(),
            (BYTES.to_vec(), 100)
        );
        assert_eq!(encoder.encode(&texture, 2000).unwrap().1, 200);
        encoder.request_keyframe();
        encoder.encode(&texture, 3000).unwrap();
        assert_eq!(calls().iter().filter(|c| **c == "register").count(), 1);
        TRACE.with(|trace| assert_eq!(trace.borrow().flags, [6, 0, 6]));
        encoder.set_bitrate(10_000_000).unwrap();
        encoder.set_bitrate(10_000_000).unwrap();
        assert_eq!(calls().iter().filter(|c| **c == "reconfigure").count(), 1);
        assert!(encoder.set_bitrate(0).is_err());
        drop(encoder);
        let calls = calls();
        assert!(calls.ends_with(&["flush", "unregister", "destroy_buffer", "destroy"]));
        assert_eq!(calls.iter().filter(|c| **c == "unmap").count(), 3);
    }
    #[test]
    fn nvenc_failures_release_only_created_handles_and_flush_before_unmapping() {
        let device = device();
        let texture = texture(&device);
        for fail in [
            "open",
            "preset",
            "init",
            "buffer",
            "register",
            "map",
            "encode",
            "lock",
            "unlock",
            "unmap",
            "reconfigure",
        ] {
            reset(Some(fail));
            if let Ok(mut encoder) = Encoder::with_api(api(), &device, Video::default(), 0) {
                if fail == "reconfigure" {
                    assert!(encoder.set_bitrate(10_000_000).is_err());
                    assert_eq!(encoder.video.bitrate, Video::default().bitrate);
                } else {
                    assert!(encoder.encode(&texture, 1000).is_err(), "{fail}");
                }
            }
            let calls = calls();
            assert_eq!(
                calls.iter().filter(|c| **c == "destroy").count(),
                1,
                "{fail}: {calls:?}"
            );
            if fail == "lock" {
                assert!(calls.windows(2).any(|p| p == ["flush", "lock"]));
            }
        }
        for malformed in 1..=4 {
            reset(None);
            TRACE.with(|trace| trace.borrow_mut().malformed = malformed);
            let mut encoder = Encoder::with_api(api(), &device, Video::default(), 0).unwrap();
            assert!(encoder.encode(&texture, 1000).is_err());
            drop(encoder);
            assert!(calls().windows(2).any(|p| p == ["unlock", "unmap"]));
        }
        reset(None);
        assert!(Encoder::with_api(api(), &device, Video::default(), 1000).is_err());
        assert!(calls().is_empty());
    }
}
