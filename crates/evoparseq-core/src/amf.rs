//! AMD's public C AMF API. Original D3D11 NV12 surfaces, no pixel readback.
use crate::config::{Video, VideoCodec};
use anyhow::{ensure, Context, Result};
use evoparseq_native_encode_sys::amf::*;
use std::{
    cell::Cell,
    ffi::c_void,
    ptr::null_mut,
    sync::Mutex,
    time::{Duration, Instant},
};
use windows::{
    core::{w, Interface, PCWSTR},
    Win32::{Graphics::Direct3D11::*, Media::MediaFoundation::IMFSample},
};

mod tile;

#[derive(Debug)]
pub(crate) struct OutputStall;
#[derive(Debug)]
pub(crate) struct AvcSliceFailure;
impl std::fmt::Display for AvcSliceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AMF AVC slice output unavailable")
    }
}
impl std::fmt::Display for OutputStall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AMF output deadline elapsed")
    }
}
impl std::error::Error for OutputStall {}
fn pending_output(
    status: AMF_RESULT,
    expired: bool,
    index: u8,
    codec: VideoCodec,
    split: bool,
) -> Result<()> {
    if status != AMF_REPEAT && status != AMF_OK {
        return check(status, "query_output");
    }
    if expired {
        log::warn!(target:crate::diagnostics::TARGET,"amf_stage=query_output deadline_elapsed=true timeout_ms=2000 codec={codec:?} split={split} chunk={index} status={status}");
        return Err(OutputStall.into());
    }
    Ok(())
}
#[test]
fn output_deadline_distinguishes_empty_buffers_and_driver_errors() {
    for status in [AMF_OK, AMF_REPEAT] {
        assert!(pending_output(status, false, 0, VideoCodec::Av1, true).is_ok());
        assert!(pending_output(status, true, 1, VideoCodec::Av1, true)
            .unwrap_err()
            .is::<OutputStall>());
    }
    assert!(
        !pending_output(AMF_CODEC_NOT_SUPPORTED, true, 0, VideoCodec::Av1, true)
            .unwrap_err()
            .is::<OutputStall>()
    );
}
fn check(code: AMF_RESULT, step: &str) -> Result<()> {
    if code != AMF_OK {
        log::warn!(target:crate::diagnostics::TARGET,"amf_stage={step} status={code}");
    }
    ensure!(code == AMF_OK, "AMF {step} failed (status={code})");
    Ok(())
}
fn check_codec(code: AMF_RESULT, step: &str, codec: VideoCodec) -> Result<()> {
    check(code, step).map_err(|error| {
        if code == AMF_CODEC_NOT_SUPPORTED {
            error.context(crate::config::EncoderIssue::Unsupported(codec))
        } else {
            error
        }
    })
}
macro_rules! call {
    ($object:expr, $method:ident $(, $arg:expr)*) => {{
        let object = $object;
        ((*(*object).pVtbl).$method.context(concat!("AMF missing ", stringify!($method)))?)(object $(, $arg)*)
    }};
}

/// All AMF reference-counted C objects inherit the AMFInterface prefix.
struct Owned<T>(*mut T);
impl<T> Owned<T> {
    fn new(raw: *mut T) -> Result<Self> {
        ensure!(!raw.is_null(), "AMF returned a null object");
        // SAFETY: successful vendor creation returns an AMFInterface-derived
        // object. Validate the inherited release entry before taking ownership.
        unsafe {
            let base = raw.cast::<AMFInterface>();
            ensure!(!(*base).pVtbl.is_null(), "AMF returned a null vtable");
            ensure!((*(*base).pVtbl).Release.is_some(), "AMF missing Release");
        }
        Ok(Self(raw))
    }
}
impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        // SAFETY: Owned holds one acquired reference and a validated prefix;
        // driver library stays loaded until all objects have been released.
        unsafe {
            let base = self.0.cast::<AMFInterface>();
            ((*(*base).pVtbl).Release.unwrap())(base);
        }
    }
}

fn integer(value: i64) -> AMFVariantStruct {
    let mut result = AMFVariantStruct {
        type_: AMF_VARIANT_INT64,
        ..Default::default()
    };
    result.__bindgen_anon_1.int64Value = value;
    result
}
fn boolean(value: bool) -> AMFVariantStruct {
    let mut result = AMFVariantStruct {
        type_: AMF_VARIANT_BOOL,
        ..Default::default()
    };
    result.__bindgen_anon_1.boolValue = value as amf_bool;
    result
}
fn settings(video: Video, rows: u32) -> Vec<(PCWSTR, AMFVariantStruct)> {
    let mut size = AMFVariantStruct {
        type_: AMF_VARIANT_SIZE,
        ..Default::default()
    };
    size.__bindgen_anon_1.sizeValue = AMFSize {
        width: video.width as i32,
        height: video.height as i32,
    };
    let mut rate = AMFVariantStruct {
        type_: AMF_VARIANT_RATE,
        ..Default::default()
    };
    rate.__bindgen_anon_1.rateValue = AMFRate {
        num: video.fps,
        den: 1,
    };
    // AMF AV1 and HEVC use distinct property namespaces and enum values.
    let vbv = integer(video.bitrate.div_ceil(video.fps).max(1000) as i64);
    if video.codec == VideoCodec::Av1 {
        return vec![
            (w!("Av1Usage"), integer(2)),
            (
                w!("Av1ColorBitDepth"),
                integer(if video.is_10bit() { 10 } else { 8 }),
            ),
            (w!("Av1FrameSize"), size),
            (w!("Av1GOPSize"), integer(0)),
            (w!("Av1HeaderInsertionMode"), integer(2)),
            (
                w!("Av1OutputColorPrimaries"),
                integer(if video.hdr { 9 } else { 1 }),
            ),
            (
                w!("Av1OutputColorTransferChar"),
                integer(if video.hdr { 16 } else { 1 }),
            ),
            (
                w!("Av1OutMatrixCoeff"),
                integer(if video.hdr { 9 } else { 1 }),
            ),
            (w!("Av1FrameRate"), rate),
            (w!("Av1EncodingLatencyMode"), integer(3)),
            (w!("Av1QualityPreset"), integer(100)),
            (w!("Av1RateControlMethod"), integer(3)),
            (w!("Av1EnablePreAnalysis"), boolean(false)),
            (w!("Av1TargetBitrate"), integer(video.bitrate.into())),
            (w!("Av1VBVBufferSize"), vbv),
            (w!("Av1QueryTimeout"), integer(50)),
        ];
    }
    if video.codec == VideoCodec::Hevc {
        return vec![
            (w!("HevcUsage"), integer(1)),
            (
                w!("HevcColorBitDepth"),
                integer(if video.is_10bit() { 10 } else { 8 }),
            ),
            (w!("HevcFrameSize"), size),
            (w!("HevcGOPSPerIDR"), integer(0)),
            (w!("HevcHeaderInsertionMode"), integer(2)),
            (
                w!("HevcOutColorPrimaries"),
                integer(if video.hdr { 9 } else { 1 }),
            ),
            (
                w!("HevcOutColorTransferChar"),
                integer(if video.hdr { 16 } else { 1 }),
            ),
            (
                w!("HevcOutMatrixCoeff"),
                integer(if video.hdr { 9 } else { 1 }),
            ),
            (w!("HevcFrameRate"), rate),
            (w!("HevcQualityPreset"), integer(10)),
            (w!("HevcRateControlMethod"), integer(3)),
            (w!("LowLatencyInternal"), boolean(true)),
            (w!("HevcEnablePreAnalysis"), boolean(false)),
            (w!("HevcTargetBitrate"), integer(video.bitrate.into())),
            (w!("HevcVBVBufferSize"), vbv),
            (w!("HevcQueryTimeout"), integer(50)),
        ];
    }
    vec![
        (
            w!("Usage"),
            integer(AMF_VIDEO_ENCODER_USAGE_ULTRA_LOW_LATENCY as i64),
        ),
        (w!("FrameSize"), size),
        (w!("FrameRate"), rate),
        (
            w!("Profile"),
            integer(AMF_VIDEO_ENCODER_PROFILE_HIGH as i64),
        ),
        (
            w!("QualityPreset"),
            integer(AMF_VIDEO_ENCODER_QUALITY_PRESET_BALANCED as i64),
        ),
        (
            w!("RateControlMethod"),
            integer(AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_CBR as i64),
        ),
        (w!("LowLatencyInternal"), boolean(true)),
        (w!("EnablePreAnalysis"), boolean(false)),
        (w!("BPicturesPattern"), integer(0)),
        (w!("TargetBitrate"), integer(video.bitrate as i64)),
        (
            w!("VBVBufferSize"),
            integer(video.bitrate.div_ceil(video.fps).max(1000) as i64),
        ),
        (w!("InitialVBVBufferFullness"), integer(64)),
        // AMF documents 0..1000; 0 disables periodic IDRs and enables
        // per-surface ForcePictureType, used for the first frame/recovery.
        (w!("IDRPeriod"), integer(0)),
        (
            w!("SlicesPerFrame"),
            integer(if rows == 0 {
                1
            } else {
                video.height.div_ceil(16).div_ceil(rows)
            } as i64),
        ),
        (w!("InputFullRangeColor"), boolean(false)),
        (w!("FullRangeColor"), boolean(false)),
        (w!("OutColorPrimaries"), integer(1)),
        (w!("OutColorTransferChar"), integer(1)),
        (w!("OutMatrixCoeff"), integer(1)),
        // Documented 50 ms blocking wait returns as soon as output is ready;
        // the outer two-second deadline handles stalls without another thread.
        (w!("QueryTimeout"), integer(50)),
    ]
}

/// The driver may retain a texture after SubmitInput. Keep the allocator's
/// IMFSample reference until its documented surface-release callback, so that
/// the capture pool cannot overwrite a still-consumed texture.
#[repr(C)]
struct Lease {
    observer: AMFSurfaceObserver,
    sample: Mutex<Option<IMFSample>>,
}
unsafe extern "C" fn surface_released(observer: *mut AMFSurfaceObserver, _: *mut AMFSurface) {
    // SAFETY: stable boxed Lease outlives component/context termination. No Rust
    // panic crosses the callback; the mutex also serializes a vendor thread.
    let lease = unsafe { &*observer.cast::<Lease>() };
    if let Ok(mut sample) = lease.sample.lock() {
        sample.take();
    }
}
static OBSERVER: AMFSurfaceObserverVtbl = AMFSurfaceObserverVtbl {
    OnSurfaceDataRelease: Some(surface_released),
};

fn startup_settings(video: Video, rows: u32, tuned: bool) -> Vec<(PCWSTR, AMFVariantStruct)> {
    let mut properties = settings(video, rows);
    if video.codec == VideoCodec::Av1 && !tuned {
        properties.retain(|(name, _)| {
            // SAFETY: settings only returns static, nul-terminated Windows literals.
            let name = unsafe { name.to_string() }.unwrap_or_default();
            matches!(
                name.as_str(),
                "Av1Usage"
                    | "Av1FrameSize"
                    | "Av1FrameRate"
                    | "Av1RateControlMethod"
                    | "Av1TargetBitrate"
            ) || (video.is_10bit()
                && matches!(
                    name.as_str(),
                    "Av1ColorBitDepth"
                        | "Av1OutputColorPrimaries"
                        | "Av1OutputColorTransferChar"
                        | "Av1OutMatrixCoeff"
                ))
        });
    }
    // VCN 4 cannot encode 1080 rows with AMF's 64x16-only alignment.
    // Apply after usage (which sets defaults) and before setting frame size.
    // This is required even on the reduced-property full-frame retry.
    if video.codec == VideoCodec::Av1 && (video.width, video.height) == (1920, 1080) {
        const ALIGN_64X16_1080P_CODED_1082: i64 = 2;
        properties.insert(
            1,
            (
                w!("Av1AlignmentMode"),
                integer(ALIGN_64X16_1080P_CODED_1082),
            ),
        );
    }
    properties
}

fn negotiate<T>(
    codec: VideoCodec,
    force_full: bool,
    mut open: impl FnMut(bool, bool) -> Result<T>,
) -> Result<T> {
    if codec != VideoCodec::Av1 && force_full {
        log::warn!(target:crate::diagnostics::TARGET,"amf_output=full_frame codec={codec:?}");
        return open(false, true);
    }
    if let Ok(encoder) = open(true, true) {
        return Ok(encoder);
    }
    if codec == VideoCodec::Av1 {
        if let Ok(encoder) = open(true, false) {
            return Ok(encoder);
        }
    }
    log::info!(target:crate::diagnostics::TARGET,"amf_subframe=unavailable");
    let full = open(false, true);
    if codec == VideoCodec::Av1 && full.is_err() {
        open(false, false)
    } else {
        full
    }
}
#[cfg(test)]
use crate::subframe::probe_tiles;
pub(crate) struct Encoder {
    component: Owned<AMFComponent>,
    context: Owned<AMFContext>,
    leases: [Box<Lease>; 2],
    video: Video,
    rows: u32,
    idr: Cell<bool>,
    missing_key: bool,
    split: bool,
    tuned: bool,
    pending: Option<(u64, u8)>,
    probe_av1: bool,
    refresh_at: Option<u64>,
    av1_tiles: tile::Picture,
    // Last: all vendor objects and callback payloads must die before unloading.
    _library: Option<libloading::os::windows::Library>,
}
impl Encoder {
    pub fn open(device: &ID3D11Device, video: Video, rows: u32, force_full: bool) -> Result<Self> {
        video.validate()?;
        // Only choose two slices for automatic AVC layout. Preserve explicit
        // slice-row requests including layouts beyond the wire chunk limit.
        let full =
            force_full || (video.codec == VideoCodec::H264 && (rows != 0 || video.height < 32));
        negotiate(video.codec, full, |split, tuned| {
            log::info!(target:crate::diagnostics::TARGET,"amf_init codec={:?} split={split} tuned={tuned}",video.codec);
            Self::open_mode(device, video, rows, split, tuned)
        })
    }
    fn open_mode(
        device: &ID3D11Device,
        video: Video,
        rows: u32,
        split: bool,
        tuned: bool,
    ) -> Result<Self> {
        // SAFETY: documented public AMF C entry point from the installed driver,
        // restricted to System32. No current-directory or PATH DLL search.
        unsafe {
            let library = libloading::os::windows::Library::load_with_flags("amfrt64.dll", 0x800)
                .context("AMD AMF driver runtime unavailable in System32")?;
            let init = library
                .get::<AMFInit_Fn>(b"AMFInit\0")?
                .context("AMF missing init")?;
            let mut factory = null_mut();
            let version = ((AMF_VERSION_MAJOR as u64) << 48)
                | ((AMF_VERSION_MINOR as u64) << 32)
                | ((AMF_VERSION_RELEASE as u64) << 16)
                | AMF_VERSION_BUILD_NUM as u64;
            check(init(version, &mut factory), "initialize")?;
            ensure!(
                !factory.is_null() && !(*factory).pVtbl.is_null(),
                "AMF null factory"
            );
            let mut context = null_mut();
            check(
                call!(factory, CreateContext, &mut context),
                "create_context",
            )?;
            let context = Owned::new(context)?;
            check(
                call!(context.0, InitDX11, device.as_raw(), AMF_DX11_0),
                "attach_d3d11_device",
            )?;
            let mut component = null_mut();
            check_codec(
                call!(
                    factory,
                    CreateComponent,
                    context.0,
                    match video.codec {
                        VideoCodec::Av1 => w!("AMFVideoEncoderHW_AV1"),
                        VideoCodec::Hevc => w!("AMFVideoEncoderHW_HEVC"),
                        VideoCodec::H264 => w!("AMFVideoEncoderVCE_AVC"),
                    }
                    .as_ptr(),
                    &mut component
                ),
                "create_encoder",
                video.codec,
            )?;
            let mut encoder = Self {
                component: Owned::new(component)?,
                context,
                leases: std::array::from_fn(|_| {
                    Box::new(Lease {
                        observer: AMFSurfaceObserver { pVtbl: &OBSERVER },
                        sample: Mutex::new(None),
                    })
                }),
                video,
                rows,
                split,
                tuned,
                pending: None,
                probe_av1: split && video.codec == VideoCodec::Av1,
                refresh_at: None,
                av1_tiles: Default::default(),
                idr: Cell::new(true),
                missing_key: false,
                _library: Some(library),
            };
            encoder.initialize()?;
            log::info!(target:crate::diagnostics::TARGET, "encoder_backend=amd_amf gpu_input=d3d11 b_frames=0");
            Ok(encoder)
        }
    }
    unsafe fn initialize(&mut self) -> Result<()> {
        // Older AMF runtimes can reject optional AV1 latency and VUI hints.
        // On retry keep the requested codec, rate and pixel format intact.
        for (name, value) in startup_settings(self.video, self.rows, self.tuned) {
            self.set(name, value)?;
        }
        if self.video.codec == VideoCodec::Av1
            && (self.video.width, self.video.height) == (1920, 1080)
        {
            log::info!(target:crate::diagnostics::TARGET,"amf_av1_alignment=64x16_1080p_coded_1082 visible_height=1080");
        }
        if self.split {
            if self.video.codec == VideoCodec::Av1 {
                self.set(w!("Av1NumTilesPerFrame"), integer(2))?;
                self.set(w!("Av1TileGroupObu"), boolean(true))?;
                // Avoid carrying entropy context from a damaged tile into later
                // inter pictures. Preserve tile-local adaptation and early output.
                // Older runtimes can reject either hint independently.
                let resilient = self.set(w!("Av1ErrorResilientMode"), boolean(true)).is_ok();
                let independent = self.set(w!("Av1CdfFrameEndUpdateMode"), integer(0)).is_ok();
                log::info!(target:crate::diagnostics::TARGET,"amf_av1_split resilient_accepted={resilient} cdf_end_disable_accepted={independent}");
                if self.tuned {
                    self.set(w!("Av1FillerData"), boolean(false))?;
                }
                self.set(w!("AV1OutputMode"), integer(1))?;
            } else if self.video.codec == VideoCodec::H264 {
                self.set(w!("SlicesPerFrame"), integer(2))?;
                self.set(w!("OutputMode"), integer(1))?;
            } else {
                self.set(w!("HevcSlicesPerFrame"), integer(2))?;
                self.set(w!("HevcOutputMode"), integer(1))?;
            }
        } else if self.video.codec == VideoCodec::Av1 && self.tuned {
            // Request a single Frame OBU explicitly on the compatibility path.
            // The reduced-property retry still works with older drivers.
            self.set(w!("Av1TileGroupObu"), boolean(false))?;
        }
        check_codec(
            call!(
                self.component.0,
                Init,
                if self.video.is_10bit() {
                    AMF_SURFACE_P010
                } else {
                    AMF_SURFACE_NV12
                },
                self.video.width as i32,
                self.video.height as i32
            ),
            "encoder_init",
            self.video.codec,
        )
    }
    unsafe fn set(&self, name: PCWSTR, value: AMFVariantStruct) -> Result<()> {
        let status = call!(self.component.0, SetProperty, name.as_ptr(), value);
        if status != AMF_OK {
            log::warn!(target:crate::diagnostics::TARGET,"amf_property={} status={status}",name.to_string().unwrap_or_default());
        }
        check(status, "set_property")
            .with_context(|| format!("AMF property {}", name.to_string().unwrap_or_default()))
    }
    pub fn slice_rows(&self) -> u32 {
        self.rows
    }
    pub fn request_keyframe(&self) {
        self.idr.set(true);
    }
    pub fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        Video {
            bitrate,
            ..self.video
        }
        .validate()?;
        if bitrate != self.video.bitrate {
            // SAFETY: component and scalar variants live through each call.
            unsafe {
                let (target, buffer) = match self.video.codec {
                    VideoCodec::H264 => (w!("TargetBitrate"), w!("VBVBufferSize")),
                    VideoCodec::Av1 => (w!("Av1TargetBitrate"), w!("Av1VBVBufferSize")),
                    VideoCodec::Hevc => (w!("HevcTargetBitrate"), w!("HevcVBVBufferSize")),
                };
                self.set(target, integer(bitrate as i64))?;
                if self.tuned {
                    self.set(
                        buffer,
                        integer(bitrate.div_ceil(self.video.fps).max(1000) as i64),
                    )?;
                }
            }
            self.video.bitrate = bitrate;
        }
        Ok(())
    }
    pub fn ensure_full(&mut self, device: &ID3D11Device) -> Result<()> {
        if self.split && self.video.codec == VideoCodec::Av1 {
            let full = Self::open_mode(device, self.video, self.rows, false, self.tuned)
                .or_else(|e| {
                    if self.tuned {
                        Self::open_mode(device, self.video, self.rows, false, false)
                    } else {
                        Err(e)
                    }
                })
                .context(crate::config::EncoderIssue::Initialization(VideoCodec::Av1))?;
            *self = full;
            self.request_keyframe();
            log::warn!(target:crate::diagnostics::TARGET,"amf_av1_output=full_frame recovery=true");
        }
        Ok(())
    }
    pub fn encode(
        &mut self,
        sample: &IMFSample,
        texture: &ID3D11Texture2D,
        timestamp: u64,
    ) -> Result<(Vec<u8>, u64)> {
        ensure!(
            timestamp <= (i64::MAX / 10) as u64,
            "AMF timestamp overflow"
        );
        // SAFETY: original GPU texture/sample, context and driver are alive on
        // this capture worker. Only compressed AMFBuffer bytes reach CPU memory.
        unsafe {
            if self.av1_tiles.ambiguous {
                self.ensure_full(&texture.GetDevice()?)?;
            }
            let lease = self
                .leases
                .iter()
                .find(|lease| lease.sample.lock().is_ok_and(|s| s.is_none()))
                .context("AMF has not released either capture surface")?;
            *lease
                .sample
                .lock()
                .map_err(|_| anyhow::anyhow!("AMF surface lease poisoned"))? = Some(sample.clone());
            let mut surface = null_mut();
            let wrapped = call!(
                self.context.0,
                CreateSurfaceFromDX11Native,
                texture.as_raw(),
                &mut surface,
                std::ptr::addr_of!(lease.observer).cast_mut()
            );
            if wrapped != AMF_OK {
                lease
                    .sample
                    .lock()
                    .map_err(|_| anyhow::anyhow!("AMF surface lease poisoned"))?
                    .take();
                check(wrapped, "wrap_nv12")?;
            }
            let surface = Owned::new(surface)?;
            call!(surface.0, SetPts, (timestamp * 10) as i64);
            call!(surface.0, SetDuration, (10_000_000 / self.video.fps) as i64);
            // Use one existing input after decoder startup. Never recapture,
            // resubmit or switch output mode to refresh the reference chain.
            let requested = self.idr.get();
            let refresh = take_startup_refresh(&mut self.refresh_at, timestamp, requested);
            if refresh {
                log::info!(target:crate::diagnostics::TARGET,"amf_av1_reference=startup_refresh");
            }
            let idr = requested || refresh;
            if idr {
                let properties: &[_] = match self.video.codec {
                    VideoCodec::H264 => &[
                        (
                            w!("ForcePictureType"),
                            integer(AMF_VIDEO_ENCODER_PICTURE_TYPE_IDR as i64),
                        ),
                        (w!("InsertSPS"), boolean(true)),
                        (w!("InsertPPS"), boolean(true)),
                    ],
                    VideoCodec::Av1 => &[
                        (w!("Av1ForceFrameType"), integer(1)),
                        (w!("Av1ForceInsertSequenceHeader"), boolean(true)),
                    ],
                    VideoCodec::Hevc => &[
                        (w!("HevcForcePictureType"), integer(2)),
                        (w!("HevcInsertHeader"), boolean(true)),
                    ],
                };
                for &(key, val) in properties {
                    check(
                        call!(surface.0, SetProperty, key.as_ptr(), val),
                        "force_idr",
                    )?;
                }
            }
            check(
                call!(self.component.0, SubmitInput, surface.0.cast()),
                "submit_picture",
            )?;
            self.idr.set(false);
            drop(surface);
            self.output(timestamp, 0, idr)
        }
    }
    pub fn drain_picture(&mut self) -> Result<Option<Vec<u8>>> {
        let Some((timestamp, index)) = self.pending.take() else {
            return Ok(None);
        };
        match unsafe { self.output(timestamp, index, false) } {
            Err(_) if self.av1_tiles.ambiguous => {
                log::warn!(target:crate::diagnostics::TARGET,"amf_av1_output=ambiguous_final_length action=full_next_picture");
                self.request_keyframe();
                Ok(None)
            }
            result => result.map(|p| Some(p.0)),
        }
    }
    unsafe fn output(
        &mut self,
        timestamp: u64,
        index: u8,
        mut key: bool,
    ) -> Result<(Vec<u8>, u64)> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let data = loop {
            let mut raw = null_mut();
            let result = call!(self.component.0, QueryOutput, &mut raw);
            if !raw.is_null() {
                let owned = Owned::new(raw)?;
                check(result, "output")?;
                break owned;
            }
            pending_output(
                result,
                Instant::now() >= deadline,
                index,
                self.video.codec,
                self.split,
            )?;
            std::thread::sleep(Duration::from_millis(1));
        };
        ensure!(
            call!(data.0, GetPts) == (timestamp * 10) as i64,
            "AMF output timestamp mismatch"
        );
        ensure!(
            call!(data.0, GetMemoryType) == AMF_MEMORY_HOST
                && call!(data.0, GetDataType) == AMF_DATA_BUFFER,
            "AMF compressed output is not a host buffer"
        );
        if self.video.codec == VideoCodec::H264 {
            let mut kind = AMFVariantStruct::default();
            check(
                call!(
                    data.0,
                    GetProperty,
                    w!("OutputDataType").as_ptr(),
                    &mut kind
                ),
                "frame_type",
            )?;
            ensure!(
                kind.type_ == AMF_VARIANT_INT64
                    && kind.__bindgen_anon_1.int64Value
                        != AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_B as i64,
                "AMF returned a B-frame"
            );
            if self.split {
                key = index == 0
                    && kind.__bindgen_anon_1.int64Value
                        == AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_IDR as i64;
            }
        }
        let iid = AMFGuid {
            data1: 0xb04b7248,
            data2: 0xb6f0,
            data3: 0x4321,
            data41: 0xb6,
            data42: 0x91,
            data43: 0xba,
            data44: 0xa4,
            data45: 0x74,
            data46: 0x0f,
            data47: 0x9f,
            data48: 0xcb,
        };
        let mut buffer: *mut c_void = null_mut();
        check(
            call!(data.0, QueryInterface, &iid, &mut buffer),
            "query_buffer",
        )?;
        let buffer = Owned::new(buffer.cast::<AMFBuffer>())?;
        let size = call!(buffer.0, GetSize);
        let bytes = call!(buffer.0, GetNative).cast::<u8>();
        ensure!(
            !bytes.is_null() && size > 0 && size <= crate::protocol::MAX_FRAME,
            "AMF invalid compressed output bounds"
        );
        let data_bytes = std::slice::from_raw_parts(bytes, size);
        if self.split {
            let mut kind = AMFVariantStruct::default();
            let name = if self.video.codec == VideoCodec::Av1 {
                w!("AV1OutputBufferType")
            } else if self.video.codec == VideoCodec::H264 {
                w!("OutputBufferType")
            } else {
                w!("HevcOutputBufferType")
            };
            let status = call!(data.0, GetProperty, name.as_ptr(), &mut kind);
            let avc = self.video.codec == VideoCodec::H264;
            // Absent slice metadata is a compatibility issue. Driver and
            // device failures must propagate with their original status.
            if avc
                && matches!(
                    status,
                    AMF_NOT_SUPPORTED | AMF_NOT_FOUND | AMF_NOT_IMPLEMENTED
                )
            {
                return Err(anyhow::anyhow!("AVC slice metadata unavailable: {status}")
                    .context(AvcSliceFailure));
            }
            check(status, "chunk type")?;
            if avc
                && (kind.type_ != AMF_VARIANT_INT64
                    || !matches!(
                        (index, kind.__bindgen_anon_1.int64Value),
                        (0, 0..=2) | (1, 2)
                    ))
            {
                return Err(anyhow::anyhow!("invalid AVC output type at slice {index}")
                    .context(AvcSliceFailure));
            }
            ensure!(kind.type_ == AMF_VARIANT_INT64, "missing AMF output type");
            match kind.__bindgen_anon_1.int64Value {
                0 if index == 0 => {
                    if self.probe_av1 {
                        log::info!(target:crate::diagnostics::TARGET,"amf_av1_output=driver_full_frame");
                        self.probe_av1 = false;
                    }
                }
                k @ (1 | 2) => {
                    let chunk = if self.video.codec == VideoCodec::Av1 {
                        let verified = key && crate::h264::Av1Inspector::key_prefix(data_bytes);
                        if key && !verified {
                            log::warn!(target:crate::diagnostics::TARGET,"amf_av1_requested_key=missing_header");
                            self.av1_tiles.ambiguous |= self.missing_key;
                            self.idr.set(true);
                        }
                        if key {
                            self.missing_key = !verified;
                        }
                        self.av1_tiles
                            .pack(data_bytes, index, k == 2, verified, self.probe_av1)?
                    } else {
                        crate::subframe::pack(data_bytes, index, k == 2, key)?
                    };
                    if k == 2 && self.probe_av1 {
                        if index > 0 {
                            self.refresh_at = Some(timestamp.saturating_add(500_000));
                        }
                        self.probe_av1 = false;
                    }
                    if k == 1 {
                        self.pending = Some((timestamp, index + 1));
                    }
                    return Ok((chunk, timestamp));
                }
                _ => anyhow::bail!("invalid AMF chunk sequence"),
            }
        }
        Ok((data_bytes.to_vec(), timestamp))
    }
}
fn take_startup_refresh(at: &mut Option<u64>, timestamp: u64, requested: bool) -> bool {
    if requested {
        *at = None;
        return false;
    }
    if at.is_some_and(|deadline| timestamp >= deadline) {
        *at = None;
        return true;
    }
    false
}
#[test]
fn refresh_is_one_shot_and_coalesces_with_requested_keys() {
    let mut at = Some(500_000);
    assert!(!take_startup_refresh(&mut at, 499_999, false));
    assert!(take_startup_refresh(&mut at, 500_000, false));
    assert!(!take_startup_refresh(&mut at, 999_999, false));
    at = Some(500_000);
    assert!(!take_startup_refresh(&mut at, 2, true));
    assert!(!take_startup_refresh(&mut at, 500_000, false));
}
impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: stop vendor work and release retained input surfaces/callbacks
        // before Owned fields, observers, samples and DLL are dropped.
        unsafe {
            if let Some(terminate) = (*(*self.component.0).pVtbl).Terminate {
                terminate(self.component.0);
            }
            if let Some(terminate) = (*(*self.context.0).pVtbl).Terminate {
                terminate(self.context.0);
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
            let properties = settings(video, 0);
            assert!(properties
                .iter()
                .any(|(key, _)| unsafe { key.to_string().unwrap() }.ends_with("TargetBitrate")));
        }
    }

    use super::*;
    use std::{cell::RefCell, sync::LazyLock};
    use windows::Win32::Media::MediaFoundation::MFCreateSample;
    #[derive(Default)]
    struct Trace {
        fail: &'static str,
        properties: Vec<String>,
        surface: *mut FakeSurface,
        pts: i64,
        avc_part: i64,
        terminated: u32,
        released: u32,
    }
    thread_local! { static TRACE: RefCell<Trace> = RefCell::default(); }
    fn failing(name: &str) -> bool {
        TRACE.with(|t| t.borrow().fail == name)
    }
    unsafe extern "C" fn release_component(_: *mut AMFComponent) -> amf_long {
        TRACE.with(|t| t.borrow_mut().released += 1);
        0
    }
    unsafe extern "C" fn release_context(_: *mut AMFContext) -> amf_long {
        TRACE.with(|t| t.borrow_mut().released += 1);
        0
    }
    unsafe extern "C" fn property(
        _: *mut AMFComponent,
        key: *const u16,
        value: AMFVariantStruct,
    ) -> AMF_RESULT {
        let name = PCWSTR(key).to_string().unwrap();
        if name == "IDRPeriod" {
            assert_eq!(value.type_, AMF_VARIANT_INT64);
            assert_eq!(value.__bindgen_anon_1.int64Value, 0);
        }
        if name == "VBVBufferSize" {
            assert!((1000..=100_000_000).contains(&value.__bindgen_anon_1.int64Value));
        }
        TRACE.with(|t| {
            t.borrow_mut()
                .properties
                .push(PCWSTR(key).to_string().unwrap())
        });
        if failing("property")
            || (failing("resilience")
                && matches!(
                    name.as_str(),
                    "Av1ErrorResilientMode" | "Av1CdfFrameEndUpdateMode"
                ))
        {
            AMF_FAIL
        } else {
            AMF_OK
        }
    }
    unsafe extern "C" fn init(
        _: *mut AMFComponent,
        format: AMF_SURFACE_FORMAT,
        width: i32,
        height: i32,
    ) -> AMF_RESULT {
        assert_eq!((format, width, height), (AMF_SURFACE_NV12, 1920, 1080));
        if failing("init") {
            AMF_FAIL
        } else {
            AMF_OK
        }
    }
    unsafe extern "C" fn terminate(_: *mut AMFComponent) -> AMF_RESULT {
        TRACE.with(|t| {
            let mut trace = t.borrow_mut();
            trace.terminated += 1;
            let surface = trace.surface;
            trace.surface = null_mut();
            drop(trace);
            if !surface.is_null() {
                release_surface(surface.cast());
            }
        });
        AMF_OK
    }
    unsafe extern "C" fn terminate_context(_: *mut AMFContext) -> AMF_RESULT {
        AMF_OK
    }
    #[repr(C)]
    struct FakeSurface {
        base: AMFSurface,
        refs: u32,
        observer: *mut AMFSurfaceObserver,
    }
    unsafe extern "C" fn release_surface(raw: *mut AMFSurface) -> amf_long {
        let surface = &mut *raw.cast::<FakeSurface>();
        surface.refs -= 1;
        if surface.refs == 0 {
            ((*(*surface.observer).pVtbl).OnSurfaceDataRelease.unwrap())(surface.observer, raw);
            drop(Box::from_raw(raw.cast::<FakeSurface>()));
        }
        0
    }
    unsafe extern "C" fn pts(_: *mut AMFSurface, value: i64) {
        TRACE.with(|t| t.borrow_mut().pts = value);
    }
    unsafe extern "C" fn duration(_: *mut AMFSurface, value: i64) {
        assert!(value > 0);
    }
    unsafe extern "C" fn surface_property(
        _: *mut AMFSurface,
        _: *const u16,
        _: AMFVariantStruct,
    ) -> AMF_RESULT {
        if failing("idr") {
            AMF_FAIL
        } else {
            AMF_OK
        }
    }
    static SURFACE_TABLE: LazyLock<AMFSurfaceVtbl> = LazyLock::new(|| AMFSurfaceVtbl {
        Release: Some(release_surface),
        SetPts: Some(pts),
        SetDuration: Some(duration),
        SetProperty: Some(surface_property),
        ..Default::default()
    });
    unsafe extern "C" fn wrap(
        _: *mut AMFContext,
        texture: *mut c_void,
        out: *mut *mut AMFSurface,
        observer: *mut AMFSurfaceObserver,
    ) -> AMF_RESULT {
        assert!(!texture.is_null());
        if failing("wrap") {
            return AMF_FAIL;
        }
        *out = Box::into_raw(Box::new(FakeSurface {
            base: AMFSurface {
                pVtbl: &*SURFACE_TABLE,
            },
            refs: 1,
            observer,
        }))
        .cast();
        AMF_OK
    }
    unsafe extern "C" fn submit(_: *mut AMFComponent, data: *mut AMFData) -> AMF_RESULT {
        if failing("submit") {
            return AMF_FAIL;
        }
        let surface = data.cast::<FakeSurface>();
        (*surface).refs += 1;
        TRACE.with(|t| t.borrow_mut().surface = surface);
        AMF_OK
    }
    #[repr(C)]
    struct FakeBuffer {
        base: AMFBuffer,
        refs: u32,
        bytes: Vec<u8>,
    }
    unsafe extern "C" fn release_buffer(raw: *mut AMFBuffer) -> amf_long {
        let b = &mut *raw.cast::<FakeBuffer>();
        b.refs -= 1;
        if b.refs == 0 {
            drop(Box::from_raw(raw.cast::<FakeBuffer>()));
        }
        0
    }
    unsafe extern "C" fn query_buffer(
        raw: *mut AMFBuffer,
        _: *const AMFGuid,
        out: *mut *mut c_void,
    ) -> AMF_RESULT {
        if failing("qi") {
            return AMF_FAIL;
        }
        (*raw.cast::<FakeBuffer>()).refs += 1;
        *out = raw.cast();
        AMF_OK
    }
    unsafe extern "C" fn buffer_pts(_: *mut AMFBuffer) -> i64 {
        TRACE.with(|t| t.borrow().pts) + i64::from(failing("pts"))
    }
    unsafe extern "C" fn memory(_: *mut AMFBuffer) -> AMF_MEMORY_TYPE {
        if failing("memory") {
            AMF_MEMORY_DX11
        } else {
            AMF_MEMORY_HOST
        }
    }
    unsafe extern "C" fn data_type(_: *mut AMFBuffer) -> AMF_DATA_TYPE {
        AMF_DATA_BUFFER
    }
    unsafe extern "C" fn frame_type(
        _: *mut AMFBuffer,
        name: *const u16,
        out: *mut AMFVariantStruct,
    ) -> AMF_RESULT {
        if PCWSTR(name).to_string().unwrap_or_default() == "OutputBufferType" {
            if failing("metadata") {
                return AMF_NOT_FOUND;
            }
            if failing("device") {
                return AMF_FAIL;
            }
            *out = integer(TRACE.with(|t| t.borrow().avc_part));
            return AMF_OK;
        }
        *out = integer(if failing("b") {
            AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_B
        } else {
            AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_IDR
        } as i64);
        AMF_OK
    }
    unsafe extern "C" fn size(raw: *mut AMFBuffer) -> usize {
        if failing("size") {
            crate::protocol::MAX_FRAME + 1
        } else {
            (*raw.cast::<FakeBuffer>()).bytes.len()
        }
    }
    unsafe extern "C" fn native(raw: *mut AMFBuffer) -> *mut c_void {
        if failing("null") {
            null_mut()
        } else {
            (*raw.cast::<FakeBuffer>()).bytes.as_mut_ptr().cast()
        }
    }
    static BUFFER_TABLE: LazyLock<AMFBufferVtbl> = LazyLock::new(|| AMFBufferVtbl {
        Release: Some(release_buffer),
        QueryInterface: Some(query_buffer),
        GetPts: Some(buffer_pts),
        GetMemoryType: Some(memory),
        GetDataType: Some(data_type),
        GetProperty: Some(frame_type),
        GetSize: Some(size),
        GetNative: Some(native),
        ..Default::default()
    });
    unsafe extern "C" fn output(_: *mut AMFComponent, out: *mut *mut AMFData) -> AMF_RESULT {
        if failing("output") {
            return AMF_FAIL;
        }
        let surface = TRACE.with(|t| {
            let mut t = t.borrow_mut();
            std::mem::replace(&mut t.surface, null_mut())
        });
        if !surface.is_null() {
            release_surface(surface.cast());
        }
        *out = Box::into_raw(Box::new(FakeBuffer {
            base: AMFBuffer {
                pVtbl: &*BUFFER_TABLE,
            },
            refs: 1,
            bytes: vec![0, 0, 0, 1, 0x65],
        }))
        .cast();
        AMF_OK
    }
    #[test]
    fn amf_hardware_contract_and_ffi_lifetimes() {
        let _runtime = unsafe { crate::windows::Runtime::start().unwrap() };
        let (device, texture) = crate::encoder_test::texture();
        let sample = unsafe { MFCreateSample().unwrap() };
        for fail in [
            "", "property", "init", "wrap", "idr", "submit", "output", "pts", "memory", "b", "qi",
            "size", "null",
        ] {
            TRACE.with(|t| {
                *t.borrow_mut() = Trace {
                    fail,
                    ..Default::default()
                }
            });
            let ct = AMFComponentVtbl {
                Release: Some(release_component),
                SetProperty: Some(property),
                Init: Some(init),
                Terminate: Some(terminate),
                SubmitInput: Some(submit),
                QueryOutput: Some(output),
                ..Default::default()
            };
            let xt = AMFContextVtbl {
                Release: Some(release_context),
                Terminate: Some(terminate_context),
                CreateSurfaceFromDX11Native: Some(wrap),
                ..Default::default()
            };
            let mut component = AMFComponent { pVtbl: &ct };
            let mut context = AMFContext { pVtbl: &xt };
            let mut encoder = Encoder {
                component: Owned::new(&mut component).unwrap(),
                context: Owned::new(&mut context).unwrap(),
                leases: std::array::from_fn(|_| {
                    Box::new(Lease {
                        observer: AMFSurfaceObserver { pVtbl: &OBSERVER },
                        sample: Mutex::new(None),
                    })
                }),
                video: Video::default(),
                rows: 8,
                split: false,
                tuned: true,
                pending: None,
                probe_av1: false,
                refresh_at: None,
                av1_tiles: Default::default(),
                idr: Cell::new(true),
                missing_key: false,
                _library: None,
            };
            let initialized = unsafe { encoder.initialize() };
            if matches!(fail, "property" | "init") {
                assert!(initialized.is_err());
            } else {
                initialized.unwrap();
                assert_eq!(encoder.slice_rows(), 8);
                let result = encoder.encode(&sample, &texture, 900_123);
                if fail.is_empty() {
                    assert_eq!(result.unwrap(), (vec![0, 0, 0, 1, 0x65], 900_123));
                    assert!(encoder
                        .leases
                        .iter()
                        .all(|l| l.sample.lock().unwrap().is_none()));
                    encoder.set_bitrate(10_000_000).unwrap();
                    encoder.set_bitrate(10_000_000).unwrap();
                    assert_eq!(encoder.video.bitrate, 10_000_000);
                    assert!(encoder.set_bitrate(0).is_err());
                    TRACE.with(|t| t.borrow_mut().fail = "property");
                    let error = encoder.set_bitrate(9_000_000).unwrap_err();
                    assert!(error.to_string().contains("TargetBitrate"));
                    assert_eq!(encoder.video.bitrate, 10_000_000);
                    TRACE.with(|t| t.borrow_mut().fail = "");
                    encoder.request_keyframe();
                    assert!(encoder.idr.get());
                    encoder.encode(&sample, &texture, 900_321).unwrap();
                    assert!(encoder.encode(&sample, &texture, u64::MAX).is_err());
                    encoder.split = true;
                    encoder.rows = 0;
                    unsafe { encoder.initialize() }.unwrap();
                    TRACE.with(|t| t.borrow_mut().avc_part = 1);
                    let (first, _) = encoder.encode(&sample, &texture, 900_400).unwrap();
                    assert_eq!(
                        crate::subframe::flags(&first).unwrap(),
                        Some((0, false, true))
                    );
                    TRACE.with(|t| t.borrow_mut().avc_part = 2);
                    let last = encoder.drain_picture().unwrap().unwrap();
                    assert_eq!(
                        crate::subframe::flags(&last).unwrap(),
                        Some((1, true, false))
                    );
                    assert!(encoder.drain_picture().unwrap().is_none());
                    TRACE.with(|t| t.borrow_mut().avc_part = 0);
                    assert_eq!(
                        encoder.encode(&sample, &texture, 900_410).unwrap().0,
                        vec![0, 0, 0, 1, 0x65]
                    );
                    TRACE.with(|t| t.borrow_mut().avc_part = 3);
                    assert!(encoder
                        .encode(&sample, &texture, 900_420)
                        .unwrap_err()
                        .is::<AvcSliceFailure>());
                    for (fault, fallback) in [("metadata", true), ("device", false)] {
                        TRACE.with(|t| t.borrow_mut().fail = fault);
                        assert_eq!(
                            encoder
                                .encode(&sample, &texture, 900_430)
                                .unwrap_err()
                                .is::<AvcSliceFailure>(),
                            fallback
                        );
                    }
                    TRACE.with(|t| t.borrow_mut().fail = "");
                    encoder.video.codec = VideoCodec::Av1;
                    encoder.split = true;
                    for failure in ["", "resilience"] {
                        TRACE.with(|t| {
                            let mut trace = t.borrow_mut();
                            trace.properties.clear();
                            trace.fail = failure;
                        });
                        unsafe { encoder.initialize() }.unwrap();
                        TRACE.with(|t| {
                            let trace = t.borrow();
                            for name in [
                                "Av1ErrorResilientMode",
                                "Av1CdfFrameEndUpdateMode",
                                "AV1OutputMode",
                            ] {
                                assert!(trace.properties.iter().any(|v| v == name));
                            }
                        });
                    }
                    encoder.split = false;
                    TRACE.with(|t| {
                        let mut trace = t.borrow_mut();
                        trace.properties.clear();
                        trace.fail = "";
                    });
                    unsafe { encoder.initialize() }.unwrap();
                    TRACE.with(|t| {
                        assert!(!t.borrow().properties.iter().any(
                            |v| v == "Av1ErrorResilientMode" || v == "Av1CdfFrameEndUpdateMode"
                        ))
                    });
                } else {
                    assert!(result.is_err(), "{fail}");
                }
            }
            drop(encoder);
            TRACE.with(|t| {
                let t = t.borrow();
                assert_eq!(t.terminated, 1);
                assert_eq!(t.released, 2);
                assert!(t.surface.is_null());
            });
        }
        drop(device);
        assert!(Owned::<AMFContext>::new(null_mut()).is_err());
        let mut bad = AMFContext {
            pVtbl: std::ptr::null(),
        };
        assert!(Owned::new(&mut bad).is_err());
        let table = AMFContextVtbl::default();
        bad.pVtbl = &table;
        assert!(Owned::new(&mut bad).is_err());
        assert!(check(AMF_FAIL, "failure").is_err());
    }
    #[test]
    fn only_explicit_codec_failure_means_unsupported() {
        for status in [AMF_CODEC_NOT_SUPPORTED, AMF_FAIL] {
            let error = check_codec(status, "test", VideoCodec::Av1).unwrap_err();
            assert_eq!(
                error.is::<crate::config::EncoderIssue>(),
                status == AMF_CODEC_NOT_SUPPORTED
            );
        }
    }
    #[test]
    fn always_prefer_working_split_output_over_full_frames() {
        for (codec, split) in [
            (VideoCodec::Hevc, false),
            (VideoCodec::H264, false),
            (VideoCodec::Av1, true),
        ] {
            assert_eq!(
                negotiate(codec, true, |s, t| Ok((s, t))).unwrap(),
                (split, true)
            );
        }
        for (codec, attempts) in [
            (
                VideoCodec::Av1,
                &[(true, true), (true, false), (false, true), (false, false)][..],
            ),
            (VideoCodec::Hevc, &[(true, true), (false, true)][..]),
            (VideoCodec::H264, &[(true, true), (false, true)][..]),
        ] {
            for success in 0..=attempts.len() {
                let mut seen = Vec::new();
                let result = negotiate(codec, false, |a, b| {
                    seen.push((a, b));
                    anyhow::ensure!(seen.len() == success + 1, "not supported");
                    Ok(())
                });
                assert_eq!(seen, attempts[..(success + 1).min(attempts.len())]);
                assert_eq!(result.is_ok(), success < attempts.len());
            }
        }
    }
    #[test]
    fn av1_probe_accepts_complete_obus_and_rejects_bad_tile_streams() {
        let data = [18, 0, 10, 1, 0, 26, 1, 16, 34, 2, 0x80, 2, 34, 2, 0xe0, 3];
        let first = |bytes: &[u8]| crate::subframe::pack(bytes, 0, false, true).unwrap();
        for at in 1..data.len() {
            let mut last = Some(crate::subframe::pack(&data[at..], 1, true, false).unwrap());
            assert_eq!(
                probe_tiles(first(&data[..at]), || Ok(last.take())).unwrap(),
                data
            );
        }
        assert_eq!(probe_tiles(data.to_vec(), || panic!()).unwrap(), data);
        assert!(probe_tiles(first(&data), || Ok(None)).is_err());
        assert!(probe_tiles(first(&data), || Ok(Some(vec![2]))).is_err());
        assert!(probe_tiles(first(&data), || Ok(Some(crate::subframe::pack(
            &[128],
            1,
            true,
            false
        )?)))
        .is_err());
        assert!(probe_tiles(first(&data), || Ok(Some(crate::subframe::pack(
            &[1],
            2,
            true,
            false
        )?)))
        .is_err());
        assert!(probe_tiles(vec![50, 1, 16], || panic!()).is_err());
        assert!(probe_tiles(vec![10, 1, 0, 50, 1, 48], || panic!()).is_err());
    }
    #[test]
    fn av1_1080_alignment_follows_live_size_across_all_attempts() {
        for codec in VideoCodec::ALL {
            for (width, height) in [(1920, 1080), (1280, 720), (2560, 1440), (1920, 1080)] {
                let video = Video {
                    codec,
                    width,
                    height,
                    fps: 120,
                    bitrate: 40_000_000,
                    ..Default::default()
                };
                let mut attempts = 0;
                let result: Result<()> = negotiate(codec, false, |_split, tuned| {
                    attempts += 1;
                    let props = startup_settings(video, 0, tuned);
                    let names: Vec<_> = props
                        .iter()
                        .map(|(name, _)| unsafe { name.to_string() }.unwrap())
                        .collect();
                    let alignment = names.iter().position(|k| k == "Av1AlignmentMode");
                    if codec == VideoCodec::Av1 && (width, height) == (1920, 1080) {
                        assert_eq!(names[0], "Av1Usage");
                        assert_eq!(alignment, Some(1));
                        let size = names.iter().position(|k| k == "Av1FrameSize").unwrap();
                        assert!(size > 1);
                        assert_eq!(props[1].1.type_, AMF_VARIANT_INT64);
                        unsafe {
                            assert_eq!(props[1].1.__bindgen_anon_1.int64Value, 2);
                            let dims = props[size].1.__bindgen_anon_1.sizeValue;
                            assert_eq!((dims.width, dims.height), (1920, 1080));
                        }
                    } else {
                        assert!(alignment.is_none());
                    }
                    anyhow::bail!("exercise next initialization mode")
                });
                assert!(result.is_err());
                if codec == VideoCodec::Av1 {
                    assert_eq!(attempts, 4);
                }
            }
        }
    }
    #[test]
    fn av1_retry_keeps_required_properties_and_hdr() {
        for hdr in [false, true] {
            let video = Video {
                codec: VideoCodec::Av1,
                hdr,
                ..Default::default()
            };
            let names = |split| {
                startup_settings(video, 0, split)
                    .into_iter()
                    .map(|(n, _)| unsafe { n.to_string() }.unwrap())
                    .collect::<Vec<_>>()
            };
            assert!(names(true).contains(&"Av1EncodingLatencyMode".to_owned()));
            let retry = names(false);
            assert_eq!(retry.len(), if hdr { 10 } else { 6 });
            for key in [
                "Av1Usage",
                "Av1AlignmentMode",
                "Av1FrameSize",
                "Av1FrameRate",
                "Av1RateControlMethod",
                "Av1TargetBitrate",
            ] {
                assert!(retry.iter().any(|k| k == key));
            }
            assert_eq!(retry.iter().any(|k| k == "Av1ColorBitDepth"), hdr);
        }
    }
    #[test]
    fn amf_frame_budget_and_settings_follow_client_values() {
        for fps in [30, 60, 120, 240] {
            for rows in [0, 1, 8] {
                let video = Video {
                    fps,
                    ..Default::default()
                };
                let settings = settings(video, rows);
                let vbv = settings
                    .iter()
                    .find(|(k, _)| unsafe { k.to_string().unwrap() } == "VBVBufferSize")
                    .unwrap()
                    .1;
                assert_eq!(
                    unsafe { vbv.__bindgen_anon_1.int64Value },
                    video.bitrate.div_ceil(fps) as i64
                );
                assert_eq!(settings.len(), 20);
            }
        }
    }
}
