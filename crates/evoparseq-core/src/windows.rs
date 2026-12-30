//! Windows capture/encode bring-up. GPU BGRA -> NV12 conversion is intentional;
//! this is GPU-resident processing, not the application's Zero copy mode.
//! Only compressed H.264 bytes are copied into CPU memory.
#[cfg(feature = "nvenc")]
mod cadence;
mod p010;
use crate::config::Video;
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::{
    mem::ManuallyDrop,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use windows::{
    core::{implement, Interface, GUID},
    Win32::{
        Foundation::{HMODULE, LUID, RECT, VARIANT_TRUE},
        Graphics::{
            Direct3D::*,
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
            Dxgi::{Common::*, *},
            Gdi::HMONITOR,
        },
        Media::MediaFoundation::*,
        System::{Com::*, Variant::*},
    },
};

pub(crate) struct Runtime;
impl Runtime {
    pub(crate) unsafe fn start() -> Result<Self> {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            CoUninitialize();
            return Err(error.into());
        }
        Ok(Self)
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

struct Activations {
    list: *mut Option<IMFActivate>,
    count: u32,
}
impl Drop for Activations {
    fn drop(&mut self) {
        unsafe {
            if !self.list.is_null() {
                for index in 0..self.count {
                    std::ptr::drop_in_place(self.list.add(index as usize));
                }
                CoTaskMemFree(Some(self.list.cast()));
            }
        }
    }
}

/// A pending async MFT event is completed without a polling timer or extra thread.
type EventSlot = Arc<(Mutex<Option<windows::core::Result<u32>>>, Condvar)>;
#[implement(IMFAsyncCallback)]
struct EventCallback {
    generator: IMFMediaEventGenerator,
    slot: EventSlot,
}
impl IMFAsyncCallback_Impl for EventCallback_Impl {
    fn GetParameters(&self, _: *mut u32, _: *mut u32) -> windows::core::Result<()> {
        Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_NOTIMPL,
        ))
    }
    fn Invoke(&self, result: windows::core::Ref<'_, IMFAsyncResult>) -> windows::core::Result<()> {
        let value = unsafe {
            self.generator
                .EndGetEvent(result.as_ref())
                .and_then(|event| {
                    event.GetStatus()?.ok()?;
                    event.GetType()
                })
        };
        let (lock, wake) = &*self.slot;
        if let Ok(mut slot) = lock.lock() {
            *slot = Some(value);
            wake.notify_one();
        }
        Ok(())
    }
}

unsafe fn uint(value: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
                ..Default::default()
            }),
        },
    }
}
unsafe fn boolean(value: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: if value {
                        VARIANT_TRUE
                    } else {
                        Default::default()
                    },
                },
                ..Default::default()
            }),
        },
    }
}

unsafe fn variant_is_zero_uint(value: &VARIANT) -> bool {
    value.Anonymous.Anonymous.vt == VT_UI4 && value.Anonymous.Anonymous.Anonymous.ulVal == 0
}

unsafe fn zero_b_frame_profile(codec: &ICodecAPI) -> u32 {
    let set = codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &uint(0));
    let verified = set.is_ok()
        || codec
            .GetValue(&CODECAPI_AVEncMPVDefaultBPictureCount)
            .is_ok_and(|value| variant_is_zero_uint(&value));
    profile_for_zero_b_frames(verified)
}

fn profile_for_zero_b_frames(property_verified: bool) -> u32 {
    if property_verified {
        eAVEncH264VProfile_High.0 as u32
    } else {
        // H.264 Baseline forbids B-slices. A driver without this optional
        // CodecAPI property must not silently use High with unknown reordering.
        eAVEncH264VProfile_Base.0 as u32
    }
}

fn update_bitrate(
    current: u32,
    requested: u32,
    query: impl FnOnce() -> windows::core::HRESULT,
    write: impl FnOnce() -> windows::core::HRESULT,
) -> Result<Option<windows::core::HRESULT>> {
    use windows::Win32::Foundation::{E_NOTIMPL, S_OK};
    if current == requested {
        return Ok(None);
    }
    let modifiable = query();
    // E_NOTIMPL means the query is unavailable, not that SetValue is rejected.
    // Preserve an explicit S_FALSE and other query failures as failures.
    if modifiable != S_OK && modifiable != E_NOTIMPL {
        modifiable.ok()?;
        bail!("selected hardware encoder reports bitrate as read-only");
    }
    let result = write();
    // SetValue's S_FALSE means read-only. Result<()> would discard that status.
    codec_write_result(result)?;
    Ok(Some(modifiable))
}

fn codec_write_result(result: windows::core::HRESULT) -> Result<()> {
    result.ok()?;
    ensure!(
        result == windows::Win32::Foundation::S_OK,
        "hardware encoder did not accept property update (HRESULT 0x{:08X})",
        result.0 as u32
    );
    Ok(())
}

unsafe fn codec_set_value(
    codec: &ICodecAPI,
    property: &GUID,
    value: &VARIANT,
) -> windows::core::HRESULT {
    // The documented COM method returns S_FALSE for read-only properties;
    // the generated Result<()> method would discard this distinction.
    (codec.vtable().SetValue)(codec.as_raw(), property, value)
}

fn request_keyframe_with(
    write: impl FnOnce(&GUID, &VARIANT) -> windows::core::HRESULT,
) -> Result<()> {
    // CODECAPI_AVEncVideoForceKeyFrame requires ULONG/VT_UI4, not VT_BOOL.
    codec_write_result(unsafe { write(&CODECAPI_AVEncVideoForceKeyFrame, &uint(1)) })
}

// Documented MFTEnum2 adapter binding: the encoder and its D3D manager must
// belong to the same adapter. No cross-adapter or software fallback.
unsafe fn adapter_attributes(luid: LUID) -> Result<IMFAttributes> {
    let mut attributes = None;
    MFCreateAttributes(&mut attributes, 1)?;
    let attributes = attributes.context("encoder adapter attributes missing")?;
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&luid.LowPart.to_le_bytes());
    bytes[4..].copy_from_slice(&luid.HighPart.to_le_bytes());
    attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &bytes)?;
    Ok(attributes)
}

unsafe fn media_type(video: Video, subtype: &GUID) -> Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
    t.SetUINT64(
        &MF_MT_FRAME_SIZE,
        (u64::from(video.width) << 32) | u64::from(video.height),
    )?;
    t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(video.fps) << 32) | 1)?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    t.SetUINT32(
        &MF_MT_VIDEO_PRIMARIES,
        (if video.hdr {
            MFVideoPrimaries_BT2020
        } else {
            MFVideoPrimaries_BT709
        })
        .0 as u32,
    )?;
    t.SetUINT32(
        &MF_MT_TRANSFER_FUNCTION,
        (if video.hdr {
            MFVideoTransFunc_2084
        } else {
            MFVideoTransFunc_709
        })
        .0 as u32,
    )?;
    t.SetUINT32(
        &MF_MT_YUV_MATRIX,
        (if video.hdr {
            MFVideoTransferMatrix_BT2020_10
        } else {
            MFVideoTransferMatrix_BT709
        })
        .0 as u32,
    )?;
    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    Ok(t)
}

struct Encoder {
    slice_rows: u32,
    transform: IMFTransform,
    activation: IMFActivate,
    input: u32,
    output: u32,
    events: EventPump,
}
struct EventPump {
    generator: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    slot: EventSlot,
    armed: bool,
}
impl EventPump {
    fn new(generator: IMFMediaEventGenerator) -> Self {
        let slot = Arc::new((Mutex::new(None), Condvar::new()));
        let callback = EventCallback {
            generator: generator.clone(),
            slot: slot.clone(),
        }
        .into();
        Self {
            generator,
            callback,
            slot,
            armed: false,
        }
    }
    unsafe fn wait(&mut self, timeout: Duration) -> Result<u32> {
        if !self.armed {
            self.generator.BeginGetEvent(&self.callback, None)?;
            self.armed = true;
        }
        let (lock, wake) = &*self.slot;
        let slot = lock
            .lock()
            .map_err(|_| anyhow!("encoder event lock poisoned"))?;
        let (mut slot, timeout) = wake
            .wait_timeout_while(slot, timeout, |s| s.is_none())
            .map_err(|_| anyhow!("encoder event lock poisoned"))?;
        ensure!(!timeout.timed_out(), "encoder event deadline expired");
        self.armed = false;
        Ok(slot
            .take()
            .ok_or_else(|| anyhow!("encoder event missing"))??)
    }
}
unsafe fn output_sample(info: MFT_OUTPUT_STREAM_INFO) -> Result<Option<IMFSample>> {
    if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 {
        return Ok(None);
    }
    ensure!(
        info.cbSize <= crate::protocol::MAX_FRAME as u32,
        "encoder output buffer exceeds limit"
    );
    let sample = MFCreateSample()?;
    let buffer = if info.cbAlignment > 0 {
        ensure!(
            info.cbAlignment.is_power_of_two(),
            "invalid encoder output alignment"
        );
        MFCreateAlignedMemoryBuffer(info.cbSize.max(1), info.cbAlignment - 1)?
    } else {
        MFCreateMemoryBuffer(info.cbSize.max(1))?
    };
    sample.AddBuffer(&buffer)?;
    Ok(Some(sample))
}
unsafe fn encoded_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    let buffer = sample.ConvertToContiguousBuffer()?;
    let mut bytes = std::ptr::null_mut();
    let mut length = 0;
    buffer.Lock(&mut bytes, None, Some(&mut length))?;
    // Validate before constructing a slice or allocating a compressed-frame
    // copy; even a successful Lock may describe an empty output sample.
    if bytes.is_null() || length == 0 || length as usize > crate::protocol::MAX_FRAME {
        buffer.Unlock()?;
        bail!("invalid encoded access unit size");
    }
    let encoded = std::slice::from_raw_parts(bytes, length as usize).to_vec();
    buffer.Unlock()?;
    Ok(encoded)
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activation.ShutdownObject();
        }
    }
}
impl Encoder {
    unsafe fn create(
        video: Video,
        manager: &IMFDXGIDeviceManager,
        luid: LUID,
        rows: u32,
    ) -> Result<Self> {
        ensure!(
            video.codec == crate::config::VideoCodec::H264,
            "requested format requires a native hardware encoder"
        );
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut list = Activations {
            list: std::ptr::null_mut(),
            count: 0,
        };
        crate::diagnostics::sync_step("mft_enumerate", || {
            let attributes = adapter_attributes(luid)?;
            MFTEnum2(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &attributes,
                &mut list.list,
                &mut list.count,
            )?;
            Ok(())
        })?;
        log::info!(target:crate::diagnostics::TARGET,"hardware_h264_candidates={}",list.count);
        let mut last_error = None;
        if !list.list.is_null() {
            for index in 0..list.count {
                if let Some(activation) = &*list.list.add(index as usize) {
                    if rows != 0 && rows <= video.height.div_ceil(16) {
                        if let Ok(encoder) = Self::activate(activation, video, manager, rows) {
                            log::info!(target:crate::diagnostics::TARGET,"h264_slice_rows_requested={rows} accepted=true");
                            return Ok(encoder);
                        }
                        let _ = activation.ShutdownObject();
                        log::warn!(target:crate::diagnostics::TARGET,"h264_slice_rows_requested={rows} fallback=encoder_default");
                    }
                    match Self::activate(activation, video, manager, 0) {
                        Ok(encoder) => {
                            log::info!(target:crate::diagnostics::TARGET,"mft_candidate={index} accepted=true");
                            return Ok(encoder);
                        }
                        Err(error) => {
                            let hresult = error
                                .downcast_ref::<windows::core::Error>()
                                .map(|e| format!("0x{:08X}", e.code().0 as u32))
                                .unwrap_or_else(|| "not_reported".into());
                            log::warn!(target:crate::diagnostics::TARGET,"mft_candidate={index} accepted=false hresult={hresult}");
                            last_error = Some(error.context(format!("hardware H.264 encoder initialization failed ({hresult}); software fallback is disabled")));
                            let _ = activation.ShutdownObject();
                        }
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("no hardware H.264 MFT was enumerated for the selected GPU; software fallback is disabled")))
    }
    unsafe fn activate(
        activation: &IMFActivate,
        video: Video,
        manager: &IMFDXGIDeviceManager,
        rows: u32,
    ) -> Result<Self> {
        use crate::diagnostics::sync_step;
        let transform: IMFTransform =
            sync_step("mft_activate_object", || Ok(activation.ActivateObject()?))?;
        let attrs = sync_step("mft_attributes", || Ok(transform.GetAttributes()?))?;
        sync_step("mft_d3d11_aware", || {
            ensure!(
                attrs.GetUINT32(&MF_SA_D3D11_AWARE)? != 0,
                "encoder is not D3D11 aware"
            );
            Ok(())
        })?;
        sync_step("mft_async", || {
            ensure!(
                attrs.GetUINT32(&MF_TRANSFORM_ASYNC)? != 0,
                "hardware encoder is not asynchronous"
            );
            Ok(())
        })?;
        sync_step("mft_async_unlock", || {
            Ok(attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?)
        })?;
        sync_step("mft_low_latency_attribute", || {
            Ok(attrs.SetUINT32(&MF_LOW_LATENCY, 1)?)
        })?;
        sync_step("mft_device_manager", || {
            Ok(transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?)
        })?;
        let codec: ICodecAPI = sync_step("mft_codec_api", || Ok(transform.cast()?))?;
        sync_step("mft_codec_low_latency", || {
            Ok(codec.SetValue(&CODECAPI_AVLowLatencyMode, &boolean(true))?)
        })?;
        let profile = zero_b_frame_profile(&codec);
        log::info!(target:crate::diagnostics::TARGET,"h264_profile={profile} zero_b_frames_evidence={}",if profile == eAVEncH264VProfile_High.0 as u32 {"codec_property"} else {"baseline_profile"});
        sync_step("mft_cbr", || {
            Ok(codec.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &uint(eAVEncCommonRateControlMode_CBR.0 as u32),
            )?)
        })?;
        sync_step("mft_initial_bitrate", || {
            Ok(codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &uint(video.bitrate))?)
        })?;
        if rows != 0 {
            // Mode 2 counts macroblock rows. Recreate with defaults on failure.
            codec_write_result(codec_set_value(
                &codec,
                &CODECAPI_AVEncSliceControlMode,
                &uint(2),
            ))?;
            codec_write_result(codec_set_value(
                &codec,
                &CODECAPI_AVEncSliceControlSize,
                &uint(rows),
            ))?;
        }
        let mut input_id = [0];
        let mut output_id = [0];
        sync_step("mft_stream_ids", || {
            match transform.GetStreamIDs(&mut input_id, &mut output_id) {
                Ok(()) => {}
                Err(error) if error.code() == windows::Win32::Foundation::E_NOTIMPL => {}
                Err(error) => return Err(error.into()),
            };
            Ok(())
        })?;
        let output = sync_step("mft_h264_media_type", || {
            media_type(video, &MFVideoFormat_H264)
        })?;
        sync_step("mft_h264_attributes", || {
            output.SetUINT32(&MF_MT_AVG_BITRATE, video.bitrate)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
            Ok(())
        })?;
        sync_step("mft_output_type", || {
            Ok(transform.SetOutputType(output_id[0], &output, 0)?)
        })?;
        sync_step("mft_input_type", || {
            Ok(transform.SetInputType(input_id[0], &media_type(video, &MFVideoFormat_NV12)?, 0)?)
        })?;
        let generator: IMFMediaEventGenerator =
            sync_step("mft_event_generator", || Ok(transform.cast()?))?;
        let events = EventPump::new(generator);
        let encoder = Self {
            slice_rows: rows,
            transform,
            activation: activation.clone(),
            input: input_id[0],
            output: output_id[0],
            events,
        };
        sync_step("mft_begin_streaming", || {
            Ok(encoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?)
        })?;
        sync_step("mft_start_stream", || {
            Ok(encoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?)
        })?;
        Ok(encoder)
    }
    unsafe fn output(&self) -> Result<(Vec<u8>, u64)> {
        let info = self.transform.GetOutputStreamInfo(self.output)?;
        let sample = output_sample(info)?;
        let mut output = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output,
            pSample: ManuallyDrop::new(sample),
            ..Default::default()
        }];
        let result = self.transform.ProcessOutput(0, &mut output, &mut 0);
        // MFT_OUTPUT_DATA_BUFFER holds COM pointers in ManuallyDrop fields.
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        drop(ManuallyDrop::take(&mut output[0].pEvents));
        result?;
        let sample = sample.ok_or_else(|| anyhow!("encoder returned no sample"))?;
        let timestamp = sample.GetSampleTime()?;
        ensure!(
            timestamp > 0,
            "encoder returned an invalid capture timestamp"
        );
        Ok((encoded_bytes(&sample)?, timestamp as u64 / 10))
    }
}

// Arm only after a successful AcquireNextFrame. Consume the release operation
// before calling DXGI: even a failed release must not be repeated by Drop.
struct Acquired<F: FnOnce() -> windows::core::Result<()>>(Option<F>);

impl<F: FnOnce() -> windows::core::Result<()>> Acquired<F> {
    fn finish(&mut self) -> Result<()> {
        if let Some(release) = self.0.take() {
            release().map_err(|error| capture_error(error, "release_frame", || Ok(false)))?;
        }
        Ok(())
    }
}

impl<F: FnOnce() -> windows::core::Result<()>> Drop for Acquired<F> {
    fn drop(&mut self) {
        // Preserve the original conversion/setup error. finish logs any release error.
        let _ = self.finish();
    }
}

#[derive(Debug)]
pub(crate) struct CaptureOutputDeadline;
impl std::fmt::Display for CaptureOutputDeadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("capture/encoder produced no output before deadline")
    }
}
impl std::error::Error for CaptureOutputDeadline {}

#[derive(Debug)]
struct FrameStateLost;
impl std::fmt::Display for FrameStateLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DXGI duplication frame state lost")
    }
}
impl std::error::Error for FrameStateLost {}

// A newly opened duplication can lose frame ownership just after its first key.
// A key alone must not replenish the session budget for this specific error.
#[cfg(feature = "devices")]
pub(crate) fn take_frame_reset(error: &anyhow::Error, used: &mut bool) -> bool {
    if *used || !error.is::<FrameStateLost>() {
        return false;
    }
    *used = true;
    true
}

#[cfg(all(test, feature = "devices"))]
#[test]
fn frame_reset_is_scoped_to_dxgi_ownership_and_bounded() {
    let invalid = || windows::core::Error::from_hresult(DXGI_ERROR_INVALID_CALL);
    let mut used = false;
    let lost = windows::core::Error::from_hresult(DXGI_ERROR_ACCESS_LOST);
    let first = capture_error(lost, "acquire_frame", || Ok(false));
    assert!(topology_transition(&first));
    assert!(!take_frame_reset(&first, &mut used));
    let blit = capture_error(invalid(), "processor_blit", || Ok(false));
    assert!(!take_frame_reset(&blit, &mut used));
    assert!(!take_frame_reset(&invalid().into(), &mut used));
    let changed = capture_error(invalid(), "acquire_frame", || Ok(true));
    assert!(topology_transition(&changed));
    assert!(!take_frame_reset(&changed, &mut used));
    let second = capture_error(invalid(), "acquire_frame", || Ok(false));
    assert!(!topology_transition(&second));
    assert!(take_frame_reset(&second, &mut used));
    assert!(!take_frame_reset(&second, &mut used));
}

fn pointer_only(present: i64, refresh: bool, pending: usize) -> bool {
    present == 0 && !refresh && pending == 0
}

#[derive(Debug)]
pub(crate) struct SdrPending;
impl std::fmt::Display for SdrPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Virtual display has not switched to SDR")
    }
}
impl std::error::Error for SdrPending {}
fn sdr_space(space: DXGI_COLOR_SPACE_TYPE) -> bool {
    matches!(
        space,
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 | DXGI_COLOR_SPACE_RGB_STUDIO_G22_NONE_P709
    )
}
#[test]
fn sdr_requires_a_known_sdr_output_regardless_of_bit_depth() {
    assert!(sdr_space(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709));
    assert!(sdr_space(DXGI_COLOR_SPACE_RGB_STUDIO_G22_NONE_P709));
    assert!(!sdr_space(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020));
    assert!(!sdr_space(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709));
}
#[derive(Debug)]
pub(crate) struct OutputUnavailable;
impl std::fmt::Display for OutputUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no attached capture output on the selected hardware GPU; use a display rendered by that GPU")
    }
}
impl std::error::Error for OutputUnavailable {}

/// Marks errors from desktop attachment/duplication, never encoder activation.
#[derive(Debug)]
pub(crate) struct DesktopUnavailable;
impl std::fmt::Display for DesktopUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("capture desktop unavailable")
    }
}
impl std::error::Error for DesktopUnavailable {}
/// Positive evidence of an input-desktop handover, not an encoder failure.
#[derive(Debug)]
pub(crate) struct DesktopChanged;
impl std::fmt::Display for DesktopChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("capture input desktop changed")
    }
}
impl std::error::Error for DesktopChanged {}
fn capture_error(
    error: windows::core::Error,
    stage: &'static str,
    changed: impl FnOnce() -> Result<bool>,
) -> anyhow::Error {
    log::warn!(target: crate::diagnostics::TARGET, "capture_api={} hresult=0x{:08X}", stage, error.code().0 as u32);
    if error.code() == DXGI_ERROR_INVALID_CALL {
        if matches!(changed(), Ok(true)) {
            return anyhow::Error::from(error).context(DesktopChanged);
        }
        // Only these two ownership calls qualify for the separate one-shot reset.
        if matches!(stage, "acquire_frame" | "release_frame") {
            return anyhow::Error::from(error).context(FrameStateLost);
        }
    }
    anyhow::Error::from(error).context(DesktopUnavailable)
}
// Only a normal SDR desktop can use the existing BGRA WGC source.
// Windows independently authorizes access to that same monitor. Keep the
// original DXGI error for the bounded desktop-transition retry if unavailable.
fn capture_source<D, W>(
    dxgi: windows::core::Result<D>,
    allow_wgc: bool,
    open: impl FnOnce() -> Result<W>,
) -> Result<(Option<D>, Option<W>)> {
    match dxgi {
        Ok(source) => Ok((Some(source), None)),
        Err(error) => {
            log::warn!(target:crate::diagnostics::TARGET,"capture_api=duplicate_output hresult=0x{:08X}",error.code().0 as u32);
            if allow_wgc && error.code() == windows::Win32::Foundation::E_ACCESSDENIED {
                match open() {
                    Ok(source) => {
                        log::info!(target:crate::diagnostics::TARGET,"capture_backend=windows_graphics_capture cursor_capture=false reason=duplication_denied");
                        return Ok((None, Some(source)));
                    }
                    Err(reason) => {
                        let code = reason
                            .downcast_ref::<windows::core::Error>()
                            .map(|e| e.code().0 as u32);
                        log::warn!(target:crate::diagnostics::TARGET,"capture_api=graphics_capture state=unavailable hresult={code:?}");
                    }
                }
            }
            Err(anyhow::Error::from(error).context(DesktopUnavailable))
        }
    }
}
#[test]
fn desktop_capture_only_falls_back_on_permitted_sdr_access_denial() {
    use windows::Win32::Foundation::E_ACCESSDENIED;
    let denied = || Err::<u8, _>(windows::core::Error::from(E_ACCESSDENIED));
    let never = || -> Result<u8> { panic!("unexpected graphics capture") };
    assert_eq!(capture_source(Ok(1), true, never).unwrap(), (Some(1), None));
    assert_eq!(
        capture_source(denied(), true, || Ok(2)).unwrap(),
        (None, Some(2))
    );
    for e in [
        capture_source(denied(), false, never).unwrap_err(),
        capture_source(denied(), true, || {
            Err::<u8, _>(anyhow::anyhow!("unavailable"))
        })
        .unwrap_err(),
    ] {
        assert!(e.is::<DesktopUnavailable>());
        assert_eq!(
            e.downcast_ref::<windows::core::Error>().unwrap().code(),
            E_ACCESSDENIED
        );
    }
    assert!(capture_source(
        Err::<u8, _>(windows::core::Error::from(DXGI_ERROR_ACCESS_LOST)),
        true,
        never
    )
    .is_err());
}
// Probe descriptors only. No surfaces or frames are allocated for rejected usages.
fn select_p010<T>(
    mut probe: impl FnMut(D3D11_VIDEO_USAGE) -> Result<Option<T>>,
) -> Result<Option<T>> {
    for usage in [
        D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
    ] {
        if let Some(value) = probe(usage)? {
            return Ok(Some(value));
        }
    }
    Ok(None)
}
#[test]
fn p010_tries_supported_usages_in_speed_order() {
    let mut calls = Vec::new();
    assert_eq!(
        select_p010(|usage| {
            calls.push(usage);
            Ok((usage == D3D11_VIDEO_USAGE_PLAYBACK_NORMAL).then_some(7))
        })
        .unwrap(),
        Some(7)
    );
    assert_eq!(
        calls,
        [
            D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            D3D11_VIDEO_USAGE_PLAYBACK_NORMAL
        ]
    );
    assert!(select_p010::<()>(|_| Ok(None)).unwrap().is_none());
    assert!(select_p010::<()>(|_| Err(anyhow::anyhow!("device lost"))).is_err());
}
enum InputPool {
    Managed(IMFVideoSampleAllocatorEx),
    // Synchronous NVENC unlocks and unmaps before the next capture.
    PackedRgb(IMFSample),
}

impl InputPool {
    fn rgb10(device: &ID3D11Device, video: Video) -> Result<Self> {
        // SAFETY: MF is initialized by the caller. The surface buffer retains the
        // texture on the encoder's D3D device for the lifetime of the sample.
        unsafe {
            let mut texture = None;
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: video.width,
                    Height: video.height,
                    Format: DXGI_FORMAT_R10G10B10A2_UNORM,
                    MipLevels: 1,
                    ArraySize: 1,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut texture),
            )?;
            let texture = texture.context("missing NVENC RGB10 target")?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateDXGISurfaceBuffer(
                &ID3D11Texture2D::IID,
                &texture,
                0,
                false,
            )?)?;
            Ok(Self::PackedRgb(sample))
        }
    }

    fn acquire(
        &mut self,
        retained: &mut Option<(IMFSample, ID3D11Texture2D)>,
        idle: bool,
    ) -> Result<IMFSample> {
        let sample = match self {
            InputPool::PackedRgb(sample) => {
                // A submission remains pending until blocking NVENC completion
                // and unmap. Never overwrite the texture while it is in flight.
                ensure!(idle, "RGB10 encoder input still pending");
                *retained = None;
                // Keep the owning COM reference across capture/conversion errors.
                // Clone only the interface handle, never the texture contents.
                sample.clone()
            }
            InputPool::Managed(pool) => {
                *retained = None;
                unsafe { pool.AllocateSample()? }
            }
        };

        Ok(sample)
    }
}

enum Conversion {
    Processor {
        video_device: ID3D11VideoDevice,
        context: ID3D11VideoContext1,
        enumerator: ID3D11VideoProcessorEnumerator,
        processor: ID3D11VideoProcessor,
    },
    Shader(p010::Converter),
}
enum Backend {
    MediaFoundation(Encoder),
    #[cfg(feature = "nvenc")]
    Nvidia(Box<crate::nvenc::Encoder>),
    #[cfg(feature = "native-encoders")]
    Amd(Box<crate::amf::Encoder>),
    #[cfg(feature = "native-encoders")]
    Intel(Box<crate::quicksync::Encoder>),
}
impl Backend {
    fn mft(&self) -> Result<&Encoder> {
        match self {
            Self::MediaFoundation(encoder) => Ok(encoder),
            #[cfg(feature = "nvenc")]
            Self::Nvidia(_) => bail!("unexpected Media Foundation operation on NVENC"),
            #[cfg(feature = "native-encoders")]
            Self::Amd(_) | Self::Intel(_) => {
                bail!("unexpected Media Foundation operation on native encoder")
            }
        }
    }
    fn slice_rows(&self) -> u32 {
        match self {
            Self::MediaFoundation(encoder) => encoder.slice_rows,
            #[cfg(feature = "nvenc")]
            Self::Nvidia(encoder) => encoder.slice_rows(),
            #[cfg(feature = "native-encoders")]
            Self::Amd(encoder) => encoder.slice_rows(),
            #[cfg(feature = "native-encoders")]
            Self::Intel(encoder) => encoder.slice_rows(),
        }
    }
    unsafe fn event(&mut self) -> Result<u32> {
        match self {
            Self::MediaFoundation(encoder) => encoder.events.wait(Duration::from_secs(2)),
            #[cfg(feature = "nvenc")]
            Self::Nvidia(_) => Ok(METransformNeedInput.0 as u32),
            #[cfg(feature = "native-encoders")]
            Self::Amd(_) | Self::Intel(_) => Ok(METransformNeedInput.0 as u32),
        }
    }
    unsafe fn submit(
        &mut self,
        sample: &IMFSample,
        texture: &ID3D11Texture2D,
        timestamp: u64,
    ) -> Result<Option<(Vec<u8>, u64)>> {
        #[cfg(not(any(feature = "nvenc", feature = "native-encoders")))]
        let _ = (texture, timestamp);
        match self {
            Self::MediaFoundation(encoder) => {
                encoder.transform.ProcessInput(encoder.input, sample, 0)?;
                Ok(None)
            }
            #[cfg(feature = "nvenc")]
            Self::Nvidia(encoder) => encoder.encode(texture, timestamp).map(Some),
            #[cfg(feature = "native-encoders")]
            Self::Amd(encoder) => encoder.encode(sample, texture, timestamp / 10).map(Some),
            #[cfg(feature = "native-encoders")]
            Self::Intel(encoder) => encoder.encode(sample, texture, timestamp / 10).map(Some),
        }
    }
}

#[cfg(feature = "devices")]
pub(crate) fn topology_transition(error: &anyhow::Error) -> bool {
    error.is::<OutputUnavailable>()
        || error.is::<DesktopChanged>()
        || error
            .downcast_ref::<windows::core::Error>()
            .is_some_and(|e| {
                matches!(
                    e.code(),
                    DXGI_ERROR_ACCESS_LOST
                        | DXGI_ERROR_SESSION_DISCONNECTED
                        | DXGI_ERROR_NOT_FOUND
                        | DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
                ) || (error.is::<DesktopUnavailable>()
                    && matches!(
                        e.code(),
                        windows::Win32::Foundation::E_ACCESSDENIED | DXGI_ERROR_UNSUPPORTED
                    ))
            })
}

fn recovery_ready(retained: bool, pending: usize, requested: bool) -> bool {
    retained && pending == 0 && requested
}
// An SDR virtual monitor can lose duplication more than once while the
// desktop settles. Only retry after progress and never wait for the display.
struct StartupRecovery {
    opened: Instant,
    last_frame: Option<u64>,
    attempts: u8,
    monitor: HMONITOR,
}
impl StartupRecovery {
    fn new(enabled: bool, monitor: HMONITOR, opened: Instant) -> Self {
        Self {
            opened,
            last_frame: None,
            attempts: if enabled { 0 } else { 2 },
            monitor,
        }
    }
    fn take(&mut self, now: Instant, frames: u64, pending: usize) -> bool {
        if self.attempts >= 2
            || pending != 0
            || self.last_frame == Some(frames)
            || now.saturating_duration_since(self.opened) > Duration::from_secs(3)
        {
            return false;
        }
        self.attempts += 1;
        self.last_frame = Some(frames);
        true
    }
    fn unchanged(&self, desc: &DXGI_OUTPUT_DESC1, bounds: [i32; 4]) -> bool {
        let rect = desc.DesktopCoordinates;
        desc.AttachedToDesktop.as_bool()
            && desc.Monitor == self.monitor
            && desc.Rotation == DXGI_MODE_ROTATION_IDENTITY
            && sdr_space(desc.ColorSpace)
            && [rect.left, rect.top, rect.right, rect.bottom] == bounds
    }
}
// Release the invalid interface before reopening it on the same D3D device.
fn replace_startup_duplication<T>(
    slot: &mut Option<T>,
    allowed: bool,
    reopen: impl FnOnce() -> Option<T>,
) -> bool {
    if !allowed {
        return false;
    }
    *slot = None;
    *slot = reopen();
    slot.is_some()
}

#[test]
fn startup_duplication_retries_require_progress_and_an_idle_encoder() {
    let now = Instant::now();
    let monitor = HMONITOR::default();
    let mut state = StartupRecovery::new(true, monitor, now);
    assert!(!StartupRecovery::new(false, monitor, now).take(now, 0, 0));
    assert!(!state.take(now, 0, 1));
    let mut slot = Some(1);
    assert!(replace_startup_duplication(
        &mut slot,
        state.take(now, 0, 0),
        || Some(2)
    ));
    assert!(!replace_startup_duplication(
        &mut slot,
        state.take(now, 0, 0),
        || panic!()
    ));
    assert_eq!(slot, Some(2));
    assert!(state.take(now + Duration::from_millis(800), 5, 0));
    assert!(!state.take(now + Duration::from_secs(1), 7, 0));
    let mut state = StartupRecovery::new(true, monitor, now);
    assert!(!state.take(now + Duration::from_millis(3001), 8, 0));
    assert!(!replace_startup_duplication(
        &mut slot,
        state.take(now, 1, 0),
        || None
    ));
    assert!(slot.is_none());
}

#[test]
fn startup_duplication_requires_the_original_active_sdr_output() {
    let state = StartupRecovery::new(true, HMONITOR::default(), Instant::now());
    let bounds = [-1920, 0, 0, 1080];
    let desc = DXGI_OUTPUT_DESC1 {
        AttachedToDesktop: true.into(),
        DesktopCoordinates: RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        },
        Rotation: DXGI_MODE_ROTATION_IDENTITY,
        ColorSpace: DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        ..Default::default()
    };
    assert!(state.unchanged(&desc, bounds));
    assert!(!state.unchanged(&desc, [0, 0, 1920, 1080]));
    for changed in [
        DXGI_OUTPUT_DESC1 {
            AttachedToDesktop: false.into(),
            ..desc
        },
        DXGI_OUTPUT_DESC1 {
            Rotation: DXGI_MODE_ROTATION_ROTATE90,
            ..desc
        },
        DXGI_OUTPUT_DESC1 {
            Monitor: HMONITOR(usize::MAX as *mut _),
            ..desc
        },
        DXGI_OUTPUT_DESC1 {
            ColorSpace: DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
            ..desc
        },
    ] {
        assert!(!state.unchanged(&changed, bounds));
    }
}
/// All COM and GPU ownership stays on the creating thread; no unsafe Send impl.
pub struct Capture {
    #[cfg(feature = "nvenc")]
    cadence: cadence::Monitor,
    gap: CaptureGap,
    cursorless: Option<crate::cursorless_capture::Capture>,
    cursorless_attempted: bool,
    cursor_composition: crate::cursor::Composition,
    retained: Option<(IMFSample, ID3D11Texture2D)>,
    meters: Arc<crate::media::Meters>,
    submitted: std::collections::VecDeque<Instant>,
    encoder: Backend,
    duplication: Option<IDXGIOutputDuplication>,
    startup_recovery: StartupRecovery,
    output: IDXGIOutput1,
    capture_bounds: [i32; 4],
    conversion: Conversion,
    allocator: InputPool,
    video: Video,
    frames: u64,
    refresh: std::cell::Cell<bool>,
    timestamp_us: Option<u64>,
    next_frame: Instant,
    input_ready: bool,
    bitrate_reported: bool,
    // Keep manager/device alive until encoder and allocator are released.
    _manager: IMFDXGIDeviceManager,
    _device: ID3D11Device,
    _runtime: Runtime,
    _desktop: crate::desktop_access::Binding,
}
impl crate::media::Source for Capture {
    fn drain_picture(&mut self) -> Result<Option<Vec<u8>>> {
        #[cfg(feature = "native-encoders")]
        if let Backend::Amd(encoder) = &mut self.encoder {
            return encoder.drain_picture();
        }
        #[cfg(feature = "native-encoders")]
        if let Backend::Intel(encoder) = &mut self.encoder {
            return encoder.drain_picture();
        }
        #[cfg(feature = "nvenc")]
        if let Backend::Nvidia(encoder) = &mut self.encoder {
            return Ok(encoder.drain_picture());
        }
        Ok(None)
    }
    fn timestamp_us(&self) -> Option<u64> {
        self.timestamp_us
    }
    fn slice_rows(&self) -> u32 {
        self.encoder.slice_rows()
    }
    fn poll(&mut self) -> Result<Option<Vec<u8>>> {
        self.poll_access_unit()
    }
    fn request_keyframe(&self) -> Result<()> {
        Capture::request_keyframe(self)
    }
    fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        Video {
            bitrate,
            ..self.video
        }
        .validate()?;
        #[cfg(feature = "native-encoders")]
        match &mut self.encoder {
            Backend::Amd(encoder) => {
                encoder.set_bitrate(bitrate)?;
                self.video.bitrate = bitrate;
                return Ok(());
            }
            Backend::Intel(encoder) => {
                encoder.set_bitrate(bitrate)?;
                self.video.bitrate = bitrate;
                return Ok(());
            }
            _ => {}
        }
        #[cfg(feature = "nvenc")]
        if let Backend::Nvidia(encoder) = &mut self.encoder {
            encoder.set_bitrate(bitrate)?;
            self.video.bitrate = bitrate;
            return Ok(());
        }
        unsafe {
            let encoder = self.encoder.mft()?;
            let codec: ICodecAPI = encoder.transform.cast()?;
            let updated = update_bitrate(
                self.video.bitrate,
                bitrate,
                || codec.IsModifiable(&CODECAPI_AVEncCommonMeanBitRate),
                || codec_set_value(&codec, &CODECAPI_AVEncCommonMeanBitRate, &uint(bitrate)),
            )
            .context("EvoParseq step failed: mft_bitrate_update")?;
            // Console writes are synchronous. Report setup evidence once, not
            // every adaptive update on the capture thread. Failures propagate.
            if !self.bitrate_reported {
                if let Some(query) = updated {
                    log::info!(target:crate::diagnostics::TARGET,"first_bitrate_update encoder_bitrate={bitrate} query_hresult=0x{:08X} write_hresult=0x00000000 evidence=set_value_accepted",query.0 as u32);
                    self.bitrate_reported = true;
                }
            }
        }
        self.video.bitrate = bitrate;
        Ok(())
    }
}
// Wall time between desktop images, including scheduling gaps. A timeout
// alone is normal on a static desktop and does not imply a driver failure.
struct CaptureGap {
    timeout_wait: Duration,
    pointer_only: u64,
    recent_fast: u8,
    last: Instant,
    timeouts: u64,
    reported: bool,
    seen: bool,
}

// Wait through the full scheduled interval, including sender spacing.
fn capture_sleep(scheduled: Instant, now: Instant) -> Duration {
    scheduled.saturating_duration_since(now)
}

impl CaptureGap {
    fn dxgi_timeout(&mut self, started: Instant, now: Instant) {
        self.timeout_wait += now.saturating_duration_since(started);
        self.observe(now, "dxgi", false);
    }

    fn cadence_break(&self, now: Instant, backend: &str) -> Option<Duration> {
        if backend != "dxgi" || !self.seen || self.recent_fast < 4 {
            return None;
        }
        let interval = now.duration_since(self.last);
        (interval >= Duration::from_millis(25)).then_some(interval)
    }
    fn new() -> Self {
        log::info!(target:crate::diagnostics::TARGET,"capture_state=waiting");
        Self {
            timeout_wait: Duration::ZERO,
            pointer_only: 0,
            recent_fast: 0,
            last: Instant::now(),
            timeouts: 0,
            reported: false,
            seen: false,
        }
    }

    fn observe(&mut self, now: Instant, backend: &str, image: bool) {
        let elapsed = now.duration_since(self.last);
        let long = elapsed >= Duration::from_millis(250);
        if !image {
            self.timeouts += 1;
            if long && !self.reported {
                self.reported = true;
                log::info!(target:crate::diagnostics::TARGET,"capture_state=gap backend={backend} elapsed_us={} timeouts={} startup={}",elapsed.as_micros(),self.timeouts,!self.seen);
            }
            return;
        }
        if long || !self.seen {
            log::info!(target:crate::diagnostics::TARGET,"capture_state=ready backend={backend} gap_us={} timeouts={} startup={} recent_fast_images={}",elapsed.as_micros(),self.timeouts,!self.seen,self.recent_fast);
        }
        self.recent_fast = if self.seen && elapsed < Duration::from_millis(25) {
            self.recent_fast.saturating_add(1)
        } else {
            0
        };
        self.seen = true;
        self.last = now;
        self.reported = false;
        self.timeouts = 0;
        self.timeout_wait = Duration::ZERO;
        self.pointer_only = 0;
    }
}

impl Drop for CaptureGap {
    fn drop(&mut self) {
        log::info!(target:crate::diagnostics::TARGET,"capture_state=closed since_image_or_open_us={} timeouts={} startup={}",self.last.elapsed().as_micros(),self.timeouts,!self.seen);
    }
}

#[test]
fn capture_wait_keeps_the_full_deadline_and_sender_spacing() {
    let now = Instant::now();
    for remaining in [1, 500, 750, 3_000, 16_667] {
        let wait = Duration::from_micros(remaining);
        let due = now + wait;
        assert_eq!(capture_sleep(due, now), wait);
        let hint = Duration::from_micros(1_000);
        assert_eq!(capture_sleep(due + hint, now), wait + hint);
        assert_eq!(capture_sleep(due, due), Duration::ZERO);
        assert_eq!(capture_sleep(due, due + hint), Duration::ZERO);
    }
}
#[test]
fn cadence_break_requires_prior_dxgi_activity() {
    let mut gap = CaptureGap::new();
    let ms = Duration::from_millis;
    let start = gap.last;
    assert_eq!(gap.cadence_break(start + ms(50), "dxgi"), None);
    for n in 1..=5 {
        gap.observe(start + ms(n * 16), "dxgi", true);
        assert_eq!(
            gap.cadence_break(gap.last + ms(25), "dxgi"),
            (n == 5).then_some(ms(25))
        );
    }
    assert_eq!(gap.cadence_break(gap.last + ms(24), "dxgi"), None);
    assert_eq!(gap.cadence_break(gap.last + ms(30), "wgc"), None);
    gap.dxgi_timeout(gap.last + ms(1), gap.last + ms(9));
    gap.dxgi_timeout(gap.last + ms(12), gap.last + ms(20));
    assert_eq!(gap.timeout_wait, ms(16));
    gap.pointer_only = 1;
    gap.observe(gap.last + ms(26), "dxgi", true);
    assert_eq!(gap.timeout_wait, Duration::ZERO);
    assert_eq!(gap.pointer_only, 0);
    assert_eq!(gap.cadence_break(gap.last + ms(26), "dxgi"), None);
    assert!(CaptureOutputDeadline.to_string().contains("deadline"));
}
#[test]
fn desktop_gap_tracks_acquisitions_not_timeout_count() {
    let mut gap = CaptureGap::new();
    let start = gap.last;
    let ms = |n| start + Duration::from_millis(n);
    gap.observe(ms(100), "dxgi", false);
    assert!(!gap.reported);
    gap.observe(ms(250), "dxgi", false);
    gap.observe(ms(350), "dxgi", false);
    assert!(gap.reported);
    assert_eq!(gap.timeouts, 3);
    assert_eq!(gap.last, start);
    gap.observe(ms(400), "dxgi", true);
    assert!(gap.seen && !gap.reported);
    assert_eq!(gap.timeouts, 0);
    gap.observe(ms(410), "dxgi", true);
    assert_eq!(gap.recent_fast, 1);
    gap.observe(ms(655), "wgc", false);
    assert!(!gap.reported);
    gap.observe(ms(660), "wgc", false);
    assert!(gap.reported);
    gap.observe(ms(670), "wgc", true);
    assert_eq!(gap.last, ms(670));
    assert_eq!(gap.recent_fast, 0);
    assert_eq!(gap.timeouts, 0);
}

impl Capture {
    unsafe fn convert_frame(
        &mut self,
        desktop: &ID3D11Texture2D,
        texture: &ID3D11Texture2D,
    ) -> Result<()> {
        match &self.conversion {
            Conversion::Shader(shader) => {
                shader.convert(&self._device, desktop, texture)
                    .inspect_err(|_| {
                        log::warn!(target:crate::diagnostics::TARGET,"capture_shader view=failed path={:?}",shader.path);
                    })
                    .context(shader.path.issue())?;
            }
            Conversion::Processor {
                video_device,
                context,
                enumerator,
                processor,
            } => {
                let mut input = None;
                video_device
                    .CreateVideoProcessorInputView(
                        desktop,
                        enumerator,
                        &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                            ..Default::default()
                        },
                        Some(&mut input),
                    )
                    .map_err(|error| {
                        capture_error(error, "processor_input_view", || {
                            self._desktop.capture_changed(true)
                        })
                    })?;
                let mut output = None;

                video_device
                    .CreateVideoProcessorOutputView(
                        texture,
                        enumerator,
                        &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                            ..Default::default()
                        },
                        Some(&mut output),
                    )
                    .map_err(|error| {
                        capture_error(error, "processor_output_view", || {
                            self._desktop.capture_changed(true)
                        })
                    })?;
                let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    pInputSurface: ManuallyDrop::new(input),
                    ..Default::default()
                };
                let converted = context.VideoProcessorBlt(
                    processor,
                    &output.context("conversion view missing")?,
                    0,
                    std::slice::from_ref(&stream),
                );
                drop(ManuallyDrop::take(&mut stream.pInputSurface));
                converted.map_err(|error| {
                    capture_error(error, "processor_blit", || {
                        self._desktop.capture_changed(true)
                    })
                })?;
            }
        }
        Ok(())
    }

    pub fn open(video: Video) -> Result<Self> {
        Self::target(video, None, Default::default(), false)
    }
    pub(crate) fn target(
        video: Video,
        name: Option<&str>,
        meters: Arc<crate::media::Meters>,
        session_vdd: bool,
    ) -> Result<Self> {
        let video = video.validate()?;
        meters.capture_progress.preparing();
        let mut desktop = crate::desktop_access::Binding::attach().map_err(|error| {
            log::warn!(target:crate::diagnostics::TARGET,"capture_api=desktop_attach state=failed");
            error.context(DesktopUnavailable)
        })?;
        unsafe {
            let runtime = Runtime::start()?;
            let adapters = crate::gpu_windows::enumerate()?;
            let identities: Vec<_> = adapters.iter().map(|a| a.preference.clone()).collect();
            let selected = if let Some(preferred) = &meters.encoder {
                Some(
                    preferred
                        .match_index(&identities)
                        .context("selected encoder GPU is unavailable or ambiguous")?,
                )
            } else {
                None
            };
            let mut found = None;
            for (index, candidate) in adapters.into_iter().enumerate() {
                if selected.is_some_and(|wanted| wanted != index) {
                    continue;
                }
                let description = candidate.handle.GetDesc1()?;
                if description.Flags & DXGI_ADAPTER_FLAG_REMOTE.0 as u32 != 0 {
                    continue;
                }
                for output_index in 0..64 {
                    let output = match candidate.handle.EnumOutputs(output_index) {
                        Ok(output) => output,
                        Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(error) => return Err(error.into()),
                    };
                    let description = output.GetDesc()?;
                    if !description.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    if name.is_none_or(|n| {
                        description
                            .DeviceName
                            .iter()
                            .copied()
                            .take_while(|v| *v != 0)
                            .eq(n.encode_utf16())
                    }) {
                        found = Some((
                            candidate.handle.clone(),
                            output.cast::<IDXGIOutput1>()?,
                            candidate.preference.clone(),
                        ));
                        break;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            let (adapter, output, identity) = found.context(OutputUnavailable)?;
            if video.hdr || session_vdd {
                let hdr_output: IDXGIOutput6 = output.cast()?;
                let desc = hdr_output.GetDesc1()?;
                let pq = desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                log::info!(target:crate::diagnostics::TARGET,"capture_hdr pq2020={pq} bits_per_color={} color_space={} requested_hdr={}",desc.BitsPerColor,desc.ColorSpace.0,video.hdr);
                if video.hdr {
                    ensure!(pq, crate::config::EncoderIssue::HdrDisplay);
                } else {
                    ensure!(sdr_space(desc.ColorSpace), SdrPending);
                }
            }
            let adapter_desc = adapter.GetDesc1()?;
            log::info!(target:crate::diagnostics::TARGET,"capture_vendor=0x{:04X} application_adapter_transfer=none provider_internal_copies=unverified", identity.vendor_id);
            // GetDesc may return DPI-virtualized bounds. Match the physical
            // duplication surface and physical input mapping, restoring the
            // caller's thread context before propagating a DXGI error.
            use windows::Win32::UI::HiDpi::{
                SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
            };
            let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
            ensure!(
                !previous.0.is_null(),
                "cannot obtain physical display coordinates"
            );
            let description = output.GetDesc();
            let restored = SetThreadDpiAwarenessContext(previous);
            ensure!(!restored.0.is_null(), "cannot restore thread DPI context");
            let output_desc = description?;
            let rect = output_desc.DesktopCoordinates;
            ensure!(
                output_desc.Rotation == DXGI_MODE_ROTATION_IDENTITY,
                "rotated displays are not implemented"
            );
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.context("D3D11 device missing")?;
            let context: ID3D11DeviceContext = context.context("D3D11 context missing")?;
            let _ = context
                .cast::<ID3D10Multithread>()?
                .SetMultithreadProtected(true);
            log::info!(target:crate::diagnostics::TARGET,"video_adapter vendor={:#x} codec={:?} hdr={} full_chroma={}",identity.vendor_id,video.codec,video.hdr,video.full_chroma);
            ensure!(
                !video.evohevc || (cfg!(feature = "nvenc") && identity.vendor_id == 0x10de),
                crate::config::EncoderIssue::Unsupported(video.codec)
            );
            ensure!(
                !video.full_chroma
                    || (((cfg!(feature = "nvenc") && identity.vendor_id == 0x10de)
                        || (cfg!(feature = "native-encoders") && identity.vendor_id == 0x8086))
                        && video.codec == crate::config::VideoCodec::Hevc),
                crate::config::EncoderIssue::Chroma
            );
            let duplication = if video.hdr {
                let hdr_output: IDXGIOutput6 = output.cast()?;
                hdr_output.DuplicateOutput1(&device, 0, &[DXGI_FORMAT_R16G16B16A16_FLOAT])
            } else {
                output.DuplicateOutput(&device)
            };
            let (duplication, cursorless) =
                capture_source(duplication, !video.hdr && desktop.is_default(), || {
                    ensure!(
                        !desktop.capture_changed(true)?,
                        "desktop changed before graphics capture"
                    );
                    crate::cursorless_capture::Capture::open(&device, output_desc.Monitor)
                })?;
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.context("DXGI manager missing")?;
            manager.ResetDevice(&device, token)?;
            let video_device: ID3D11VideoDevice = device.cast()?;
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: video.fps,
                    Denominator: 1,
                },
                InputWidth: (rect.right - rect.left) as u32,
                InputHeight: (rect.bottom - rect.top) as u32,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: video.fps,
                    Denominator: 1,
                },
                OutputWidth: video.width,
                OutputHeight: video.height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let nvidia = cfg!(feature = "nvenc") && identity.vendor_id == 0x10de;
            let deep444 = video.full_chroma && video.is_10bit();
            let enumerator = if deep444 {
                None
            } else if video.is_10bit() {
                let (input, source, destination, issue) = if video.hdr {
                    (
                        DXGI_FORMAT_R16G16B16A16_FLOAT,
                        DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
                        crate::config::EncoderIssue::HdrFormat,
                    )
                } else {
                    (
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                        crate::config::EncoderIssue::TenBit,
                    )
                };
                let selected = select_p010(|usage| {
                    let profile = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                        Usage: usage,
                        ..desc
                    };
                    let candidate = video_device.CreateVideoProcessorEnumerator(&profile)?;
                    let read = candidate.CheckVideoProcessorFormat(input)?
                        & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32
                        != 0;
                    let write = candidate.CheckVideoProcessorFormat(DXGI_FORMAT_P010)?
                        & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32
                        != 0;
                    let convert = read
                        && write
                        && candidate
                            .cast::<ID3D11VideoProcessorEnumerator1>()?
                            .CheckVideoProcessorFormatConversion(
                                input,
                                source,
                                DXGI_FORMAT_P010,
                                destination,
                            )?
                            .as_bool();
                    log::info!(target:crate::diagnostics::TARGET,
                        "capture_p010 usage={} input={read} output={write} conversion={convert}", usage.0);
                    Ok(convert.then_some(candidate))
                })?;
                ensure!(!video.hdr || selected.is_some() || nvidia, issue);
                selected
            } else {
                let candidate = video_device.CreateVideoProcessorEnumerator(&desc)?;
                ensure!(
                    candidate.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)?
                        & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32
                        != 0,
                    "BGRA video input unsupported"
                );
                if video.full_chroma {
                    let ayuv = candidate.CheckVideoProcessorFormat(DXGI_FORMAT_AYUV)?
                        & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32
                        != 0;
                    log::info!(target:crate::diagnostics::TARGET,"capture_444 ayuv_processor={ayuv}");
                    ensure!(ayuv || nvidia, crate::config::EncoderIssue::Chroma);
                    ayuv.then_some(candidate)
                } else {
                    ensure!(
                        candidate.CheckVideoProcessorFormat(DXGI_FORMAT_NV12)?
                            & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32
                            != 0,
                        crate::config::EncoderIssue::Capture
                    );
                    Some(candidate)
                }
            };
            let conversion = if let Some(enumerator) = enumerator {
                let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
                let video_context: ID3D11VideoContext1 = context.cast()?;
                video_context.VideoProcessorSetStreamFrameFormat(
                    &processor,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                video_context.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    if video.hdr {
                        DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
                    } else {
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                    },
                );
                video_context.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    if video.hdr {
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020
                    } else {
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                    },
                );
                let target = RECT {
                    left: 0,
                    top: 0,
                    right: video.width as i32,
                    bottom: video.height as i32,
                };
                video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&target));
                video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
                Conversion::Processor {
                    video_device,
                    context: video_context,
                    enumerator,
                    processor,
                }
            } else {
                let path = if deep444 {
                    p010::Path::Deep444 {
                        hdr: video.hdr,
                        rgb: nvidia,
                    }
                } else if video.hdr {
                    p010::Path::Hdr
                } else if video.full_chroma {
                    p010::Path::Ayuv
                } else {
                    p010::Path::Sdr
                };
                let shader=p010::Converter::new(&device,video.width,video.height,path)
                    .inspect_err(|_|log::warn!(target:crate::diagnostics::TARGET,"capture_shader init=failed path={path:?}"))
                    .context(path.issue())?;
                log::info!(target:crate::diagnostics::TARGET,"capture_shader path={path:?} destination=encoder_planes");
                Conversion::Shader(shader)
            };
            let allocator = if deep444 && nvidia {
                InputPool::rgb10(&device, video)?
            } else {
                let allocator: IMFVideoSampleAllocatorEx = {
                    let mut raw = std::ptr::null_mut();
                    MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
                    IMFVideoSampleAllocatorEx::from_raw(raw)
                };
                allocator.SetDirectXManager(&manager)?;
                // A fixed two-sample pool is recycled only when the encoder releases
                // its references. No overwrite of in-flight encoder textures.
                let mut attributes = None;
                MFCreateAttributes(&mut attributes, 1)?;
                let attributes = attributes.context("allocator attributes missing")?;
                attributes.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)?;
                // oneVPL requires progressive NV12 allocation dimensions aligned to
                // 16; the VP still writes the visible destination rectangle. Crop
                // dimensions remain the requested stream size; no extra GPU copy.
                let allocation_video =
                    if cfg!(feature = "native-encoders") && identity.vendor_id == 0x8086 {
                        Video {
                            width: video.width.div_ceil(16) * 16,
                            height: video.height.div_ceil(16) * 16,
                            ..video
                        }
                    } else {
                        video
                    };
                allocator.InitializeSampleAllocatorEx(
                    2,
                    2,
                    &attributes,
                    &media_type(
                        allocation_video,
                        if deep444 {
                            &MFVideoFormat_Y410
                        } else if video.is_10bit() {
                            &MFVideoFormat_P010
                        } else if video.full_chroma {
                            &MFVideoFormat_AYUV
                        } else {
                            &MFVideoFormat_NV12
                        },
                    )?,
                )?;
                InputPool::Managed(allocator)
            };
            let rows = if video.codec == crate::config::VideoCodec::H264 {
                meters.slice_rows.load(std::sync::atomic::Ordering::Relaxed)
            } else {
                0
            };
            if video.is_10bit() {
                log::info!(target:crate::diagnostics::TARGET,"capture_p010 allocator=ready stage=encoder_open");
            }
            let encoder = match identity.vendor_id {
                #[cfg(feature = "nvenc")]
                0x10de => crate::nvenc::Encoder::open(&device, video, rows)
                    .map(Box::new)
                    .map(Backend::Nvidia),
                #[cfg(feature = "native-encoders")]
                0x1002 => crate::amf::Encoder::open(
                    &device,
                    video,
                    rows,
                    if video.codec == crate::config::VideoCodec::H264 {
                        meters
                            .amf_avc_full
                            .load(std::sync::atomic::Ordering::Acquire)
                    } else {
                        meters
                            .amf_hevc_full
                            .load(std::sync::atomic::Ordering::Acquire)
                    },
                )
                .map(Box::new)
                .map(Backend::Amd),
                #[cfg(feature = "native-encoders")]
                0x8086 => crate::quicksync::Encoder::open(&device, video, rows)
                    .map(Box::new)
                    .map(Backend::Intel),
                _ => Encoder::create(video, &manager, adapter_desc.AdapterLuid, rows)
                    .map(Backend::MediaFoundation),
            }
            .map_err(|error| {
                if error.is::<crate::config::EncoderIssue>() {
                    error
                } else {
                    error.context(crate::config::EncoderIssue::startup(video, true))
                }
            })?;
            let cursorless_attempted = cursorless.is_some();
            meters.capture_progress.waiting();
            *meters.active_gpu.lock().unwrap() = Some(identity.luid);
            *meters.output.lock().unwrap() = Some([rect.left, rect.top, rect.right, rect.bottom]);
            Ok(Self {
                cursorless,
                cursorless_attempted,
                cursor_composition: Default::default(),
                meters,
                retained: None,
                submitted: Default::default(),
                encoder,
                duplication,
                startup_recovery: StartupRecovery::new(
                    session_vdd && !video.hdr && !cursorless_attempted,
                    output_desc.Monitor,
                    Instant::now(),
                ),
                output,
                capture_bounds: [rect.left, rect.top, rect.right, rect.bottom],
                conversion,
                allocator,
                video,
                frames: 0,
                refresh: std::cell::Cell::new(true),
                timestamp_us: None,
                #[cfg(feature = "nvenc")]
                cadence: cadence::Monitor::new(session_vdd),
                gap: CaptureGap::new(),
                next_frame: Instant::now(),
                input_ready: false,
                bitrate_reported: false,
                _manager: manager,
                _device: device,
                _runtime: runtime,
                _desktop: desktop,
            })
        }
    }
    pub fn next_access_unit(&mut self) -> Result<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(bytes) = self.poll_access_unit()? {
                return Ok(bytes);
            }
            ensure!(
                Instant::now() < deadline,
                "desktop did not change during capture diagnostic"
            );
        }
    }
    // Keep an original NV12 allocator lease solely for explicit decoder recovery.
    // Static desktop timeouts never schedule additional encoding.
    fn recover_idle(&mut self, repeat: bool) -> Result<Option<Vec<u8>>> {
        if !recovery_ready(
            self.retained.is_some(),
            self.submitted.len(),
            self.refresh.get() || repeat,
        ) {
            return Ok(None);
        }
        if (!repeat || self.refresh.get())
            && self
                ._desktop
                .capture_changed(true)
                .context(DesktopUnavailable)?
        {
            return Err(DesktopChanged.into());
        }
        let (sample, texture) = self.retained.as_ref().unwrap();
        let now = crate::clock::now_100ns()?;
        let start = Instant::now();
        unsafe {
            sample.SetSampleTime(i64::try_from(now)?)?;
            sample.SetSampleDuration(self.video.duration_100ns())?;
        }
        self.submitted.push_back(start);
        let output = unsafe { self.encoder.submit(sample, texture, now)? };
        self.input_ready = false;
        self.refresh.set(false);
        self.frames += 1;
        let Some((bytes, stamp)) = output else {
            return Ok(None);
        };
        self.submitted.pop_front();
        self.timestamp_us = Some(stamp);
        self.meters
            .record_encode(start.elapsed().as_micros().max(1) as u32);
        Ok(Some(bytes))
    }
    pub fn poll_access_unit(&mut self) -> Result<Option<Vec<u8>>> {
        #[cfg(any(feature = "native-encoders", feature = "nvenc"))]
        if (self.refresh.get() || self.frames == 0)
            && self.video.codec == crate::config::VideoCodec::Av1
            && self
                .meters
                .av1_full
                .load(std::sync::atomic::Ordering::Acquire)
        {
            match &mut self.encoder {
                #[cfg(feature = "native-encoders")]
                Backend::Amd(encoder) => encoder.ensure_full(&self._device)?,
                #[cfg(feature = "native-encoders")]
                Backend::Intel(encoder) => encoder.ensure_full(&self._device)?,
                #[cfg(feature = "nvenc")]
                Backend::Nvidia(encoder) => encoder.ensure_full(),
                Backend::MediaFoundation(_) => {}
            }
        }
        if self
            ._desktop
            .capture_changed(false)
            .context(DesktopUnavailable)?
        {
            return Err(DesktopChanged.into());
        }
        unsafe {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                ensure!(Instant::now() < deadline, CaptureOutputDeadline);
                let event = if self.input_ready {
                    METransformNeedInput.0 as u32
                } else {
                    self.encoder.event()?
                };
                match event {
                    event if event == METransformNeedInput.0 as u32 => {
                        self.input_ready = true;
                        let now = Instant::now();
                        // Apply a one-shot sender hint before acquiring the desktop.
                        // Never hold a texture or defer an explicit recovery for it.
                        let extra = self.meters.take_spacing();
                        let fixed = self
                            .meters
                            .fixed_fps
                            .load(std::sync::atomic::Ordering::Acquire);
                        let repeat =
                            recovery_ready(self.retained.is_some(), self.submitted.len(), fixed);
                        if !fixed && !self.refresh.get() {
                            self.next_frame += Duration::from_micros(u64::from(extra));
                        }
                        let sleep = capture_sleep(self.next_frame, now);
                        if !sleep.is_zero() {
                            std::thread::sleep(sleep);
                        }
                        let woke = Instant::now();
                        let wake_late = woke.saturating_duration_since(self.next_frame);
                        self.next_frame = crate::deadline::next_capture(
                            self.next_frame,
                            woke,
                            Duration::from_nanos(1_000_000_000 / u64::from(self.video.fps)),
                        );
                        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                        let mut acquired = Acquired(None);
                        let mut cursorless_frame = None;
                        let captured = Instant::now();
                        let desktop = if let Some(source) = &self.cursorless {
                            match source.next(repeat) {
                                Ok(Some((frame, texture))) => {
                                    cursorless_frame = Some(frame);
                                    self.meters.set_cursor_composition(2);
                                    texture
                                }
                                Ok(None) => {
                                    if repeat {
                                        return self.recover_idle(true);
                                    }
                                    self.meters.capture_progress.timeout();
                                    self.gap.observe(Instant::now(), "wgc", false);
                                    return self.recover_idle(repeat);
                                }
                                Err(_) => {
                                    self.cursorless = None;
                                    self.cursor_composition = Default::default();
                                    self.meters.set_cursor_composition(0);
                                    self.duplication = Some(
                                        self.output
                                            .DuplicateOutput(&self._device)
                                            .context(DesktopUnavailable)?,
                                    );
                                    log::info!(target:crate::diagnostics::TARGET,"capture_backend=desktop_duplication reason=cursorless_capture_unavailable");
                                    return Ok(None);
                                }
                            }
                        } else {
                            let duplication = self
                                .duplication
                                .as_ref()
                                .context("missing capture backend")?;
                            let mut resource = None;
                            // An explicit recovery can reuse the retained allocator
                            // surface immediately if the desktop is unchanged.
                            let timeout = if repeat
                                || self.video.evohevc
                                    && recovery_ready(
                                        self.retained.is_some(),
                                        self.submitted.len(),
                                        self.refresh.get(),
                                    ) {
                                0
                            } else {
                                100
                            };
                            match duplication.AcquireNextFrame(timeout, &mut info, &mut resource) {
                                Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                                    if repeat {
                                        return self.recover_idle(true);
                                    }
                                    self.meters.capture_progress.timeout();
                                    self.gap.dxgi_timeout(captured, Instant::now());
                                    return self.recover_idle(repeat);
                                }
                                Err(error) if error.code() == DXGI_ERROR_ACCESS_LOST => {
                                    let lost = Instant::now();
                                    let allowed = self.startup_recovery.take(
                                        lost,
                                        self.frames,
                                        self.submitted.len(),
                                    );
                                    if replace_startup_duplication(
                                        &mut self.duplication,
                                        allowed,
                                        || {
                                            if self._desktop.capture_changed(true).ok()? {
                                                return None;
                                            }
                                            let output: IDXGIOutput6 = self.output.cast().ok()?;
                                            let desc = output.GetDesc1().ok()?;
                                            if !self
                                                .startup_recovery
                                                .unchanged(&desc, self.capture_bounds)
                                            {
                                                return None;
                                            }
                                            self.output.DuplicateOutput(&self._device).ok()
                                        },
                                    ) {
                                        self.retained = None;
                                        self.cursor_composition = Default::default();
                                        self.meters.set_cursor_composition(0);
                                        self.next_frame = Instant::now();
                                        log::info!(target:crate::diagnostics::TARGET,"capture_recovery=duplication_only reason=startup_access_lost attempt={} frames={} elapsed_us={}",self.startup_recovery.attempts,self.frames,lost.elapsed().as_micros());
                                        return Ok(None);
                                    }
                                    return Err(capture_error(error, "acquire_frame", || {
                                        self._desktop.capture_changed(true)
                                    }));
                                }
                                result => result.map_err(|error| {
                                    capture_error(error, "acquire_frame", || {
                                        self._desktop.capture_changed(true)
                                    })
                                })?,
                            }
                            let owner = duplication.clone();
                            acquired.0 = Some(move || owner.ReleaseFrame());
                            #[cfg(feature = "devices")]
                            // Never block capture on the network worker reading a cursor bitmap.
                            let separate = match self.meters.driver_pointer.try_lock() {
                                Ok(pointer) => {
                                    pointer.as_ref().is_some_and(crate::vdd::Pointer::active)
                                }
                                Err(_) => {
                                    self.meters
                                        .cursor_composition
                                        .load(std::sync::atomic::Ordering::Acquire)
                                        == 2
                                }
                            };
                            #[cfg(not(feature = "devices"))]
                            let separate = false;
                            let composition = if separate {
                                2
                            } else {
                                self.cursor_composition.update(
                                    info.LastMouseUpdateTime != 0,
                                    info.PointerPosition.Visible.as_bool(),
                                    crate::cursor::sample,
                                    self.capture_bounds,
                                )
                            };
                            self.meters.set_cursor_composition(composition);
                            if !self.video.hdr && composition == 1 && !self.cursorless_attempted {
                                self.cursorless_attempted = true;
                                let monitor = self.output.GetDesc()?.Monitor;
                                if let Ok(source) =
                                    crate::cursorless_capture::Capture::open(&self._device, monitor)
                                {
                                    acquired.finish()?;
                                    self.duplication = None;
                                    self.cursorless = Some(source);
                                    self.meters.set_cursor_composition(2);
                                    log::info!(target:crate::diagnostics::TARGET,"capture_backend=windows_graphics_capture cursor_capture=false reason=embedded_pointer");
                                    return Ok(None);
                                }
                            }
                            if pointer_only(
                                info.LastPresentTime,
                                self.refresh.get(),
                                self.submitted.len(),
                            ) {
                                self.gap.pointer_only = self.gap.pointer_only.saturating_add(1);
                                if !fixed {
                                    self.next_frame = Instant::now();
                                }
                                acquired.finish()?;
                                return self.recover_idle(repeat);
                            }
                            resource
                                .context("desktop texture missing")?
                                .cast::<ID3D11Texture2D>()?
                        };
                        let backend = if cursorless_frame.is_some() {
                            "wgc"
                        } else {
                            "dxgi"
                        };
                        let acquired_at = Instant::now();
                        // DXGI exposes accumulated updates, not application intent.
                        // A timeout alone cannot distinguish a still scene from a stall.
                        if let Some(interval) = self.gap.cadence_break(acquired_at, backend) {
                            log::info!(target:crate::diagnostics::TARGET,"dxgi_cadence_break interval_us={} wake_late_us={} acquire_us={} timeouts={} accumulated_frames={} desktop_update={} timeout_wait_us={} pointer_only={}",interval.as_micros(),wake_late.as_micros(),acquired_at.saturating_duration_since(captured).as_micros(),self.gap.timeouts,info.AccumulatedFrames,info.LastPresentTime>0,self.gap.timeout_wait.as_micros(),self.gap.pointer_only);
                        }
                        self.gap.observe(acquired_at, backend, true);
                        if self.video.hdr {
                            let mut d = D3D11_TEXTURE2D_DESC::default();
                            desktop.GetDesc(&mut d);
                            ensure!(
                                d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT,
                                crate::config::EncoderIssue::HdrFormat
                            );
                        }
                        if self.frames == 0 {
                            self.meters.capture_progress.captured();
                        }
                        let preparing = Instant::now();
                        self.meters.acquire_peak.fetch_max(
                            preparing.duration_since(captured).as_micros().max(1) as u32,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        let sample = self
                            .allocator
                            .acquire(&mut self.retained, self.submitted.is_empty())?;
                        let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
                        let mut raw = std::ptr::null_mut();
                        buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
                        let texture = ID3D11Texture2D::from_raw(raw);
                        ensure!(
                            buffer.GetSubresourceIndex()? == 0,
                            "unexpected allocator texture subresource"
                        );
                        self.convert_frame(&desktop, &texture)?;
                        // Only the allocator texture is submitted to the encoder.
                        // No more commands use the duplication surface after conversion.
                        drop(desktop);
                        acquired.finish()?;
                        // A newly acquired source can predate the last repeated submission.
                        let captured_at = if fixed {
                            crate::clock::now_100ns()?
                        } else if let Some(frame) = &cursorless_frame {
                            u64::try_from(frame.0.SystemRelativeTime()?.Duration)?
                        } else if info.LastPresentTime > 0 {
                            crate::clock::from_ticks(info.LastPresentTime)?
                        } else {
                            crate::clock::now_100ns()?
                        };
                        sample.SetSampleTime(i64::try_from(captured_at)?)?;
                        sample.SetSampleDuration(self.video.duration_100ns())?;
                        self.meters.prepare_peak.fetch_max(
                            preparing.elapsed().as_micros().max(1) as u32,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        self.meters.capture.store(
                            captured.elapsed().as_micros().max(1) as u32,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        ensure!(self.submitted.len() < 32, "excessive encoder backlog");
                        self.submitted.push_back(Instant::now());
                        let immediate = self.encoder.submit(&sample, &texture, captured_at)?;
                        self.retained = Some((sample, texture));
                        self.input_ready = false;
                        self.refresh.set(false);
                        self.frames += 1;
                        if let Some((bytes, timestamp)) = immediate {
                            self.timestamp_us = Some(timestamp);
                            if let Some(submitted) = self.submitted.pop_front() {
                                self.meters
                                    .record_encode(submitted.elapsed().as_micros().max(1) as u32);
                                #[cfg(feature = "nvenc")]
                                if let Backend::Nvidia(enc) = &self.encoder {
                                    self.cadence.record(
                                        enc.phases_us,
                                        info.AccumulatedFrames,
                                        self.video.fps,
                                        &self.output,
                                    );
                                }
                            }
                            return Ok(Some(bytes));
                        }
                    }
                    event if event == METransformHaveOutput.0 as u32 => {
                        let encoder = self.encoder.mft()?;
                        let (bytes, timestamp) = encoder.output()?;
                        self.timestamp_us = Some(timestamp);
                        if let Some(submitted) = self.submitted.pop_front() {
                            self.meters
                                .record_encode(submitted.elapsed().as_micros().max(1) as u32);
                        }
                        return Ok(Some(bytes));
                    }
                    event if event == MEError.0 as u32 => {
                        bail!("encoder reported an asynchronous error")
                    }
                    _ => {}
                }
            }
        }
    }
    pub fn submitted_frames(&self) -> u64 {
        self.frames
    }
    pub fn request_keyframe(&self) -> Result<()> {
        #[cfg(feature = "native-encoders")]
        match &self.encoder {
            Backend::Amd(encoder) => {
                encoder.request_keyframe();
                self.refresh.set(true);
                return Ok(());
            }
            Backend::Intel(encoder) => {
                encoder.request_keyframe();
                self.refresh.set(true);
                return Ok(());
            }
            _ => {}
        }
        #[cfg(feature = "nvenc")]
        if let Backend::Nvidia(encoder) = &self.encoder {
            encoder.request_keyframe();
            self.refresh.set(true);
            return Ok(());
        }
        unsafe {
            let encoder = self.encoder.mft()?;
            let codec: ICodecAPI = encoder.transform.cast()?;
            request_keyframe_with(|property, value| codec_set_value(&codec, property, value))?;
            self.refresh.set(true);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frame_release_is_once_only_on_success_and_early_exit() {
        let calls = std::cell::Cell::new(0);
        let release = || {
            calls.set(calls.get() + 1);
            Ok(())
        };
        let mut frame = Acquired(None);
        frame.finish().unwrap();
        assert_eq!(calls.get(), 0);
        frame.0 = Some(release);
        frame.finish().unwrap();
        assert_eq!(calls.get(), 1);
        drop(frame);
        assert_eq!(calls.get(), 1);
        drop(Acquired(Some(release)));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn failed_release_is_reported_without_double_release() {
        let mut calls = 0;
        let mut frame = Acquired(Some(|| {
            calls += 1;
            Err(windows::core::Error::from_hresult(DXGI_ERROR_INVALID_CALL))
        }));
        let error = frame.finish().unwrap_err();
        assert!(error.is::<FrameStateLost>());
        drop(frame);
        assert_eq!(calls, 1);
    }

    #[test]
    fn invalid_capture_calls_require_positive_desktop_switch_evidence() {
        let invalid = || windows::core::Error::from_hresult(DXGI_ERROR_INVALID_CALL);
        for changed in [false, true] {
            let error = capture_error(invalid(), "fixture_capture", || Ok(changed));
            assert_eq!(error.is::<DesktopChanged>(), changed);
            #[cfg(feature = "devices")]
            assert_eq!(topology_transition(&error), changed);
        }
        let error = capture_error(invalid(), "fixture_capture", || {
            anyhow::bail!("desktop unknown")
        });
        assert!(!error.is::<DesktopChanged>());
        let error = capture_error(
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_UNEXPECTED),
            "fixture_capture",
            || panic!("unrelated error must not query desktop"),
        );
        assert!(!error.is::<DesktopChanged>());
        #[cfg(feature = "devices")]
        assert!(
            !topology_transition(&anyhow::Error::from(invalid())),
            "encoder INVALID_CALL remains fatal"
        );
    }
    #[test]
    fn unchanged_desktop_is_only_encoded_for_explicit_decoder_recovery() {
        for retained in [false, true] {
            for pending in [0, 1, 2] {
                assert!(!recovery_ready(retained, pending, false));
                assert_eq!(
                    recovery_ready(retained, pending, true),
                    retained && pending == 0
                );
            }
        }
    }
    #[test]
    fn skip_unchanged_pixels_only_after_encoder_output() {
        assert!(pointer_only(0, false, 0));
        assert!(!pointer_only(1, false, 0));
        assert!(!pointer_only(0, true, 0));
        assert!(!pointer_only(0, false, 1));
    }
    #[test]
    fn bitrate_query_unavailability_is_not_read_only_and_writes_need_s_ok() {
        use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, E_NOTIMPL, S_FALSE, S_OK};
        assert_eq!(
            update_bitrate(
                5_000_000,
                5_000_000,
                || panic!("unchanged bitrate must not query"),
                || panic!("unchanged bitrate must not write"),
            )
            .unwrap(),
            None
        );
        for query in [S_OK, E_NOTIMPL] {
            let called = std::cell::Cell::new(false);
            let applied = update_bitrate(
                20_000_000,
                5_000_000,
                || query,
                || {
                    called.set(true);
                    S_OK
                },
            )
            .unwrap();
            assert_eq!(applied, Some(query));
            assert!(called.get());
            for write in [S_FALSE, E_FAIL] {
                assert!(update_bitrate(20_000_000, 5_000_000, || query, || write).is_err());
            }
        }
        for query in [S_FALSE, E_ACCESSDENIED] {
            assert!(update_bitrate(
                20_000_000,
                5_000_000,
                || query,
                || panic!("explicit rejection must not write")
            )
            .is_err());
        }
        let error = update_bitrate(20_000_000, 5_000_000, || E_NOTIMPL, || E_FAIL).unwrap_err();
        assert_eq!(
            error.downcast_ref::<windows::core::Error>().unwrap().code(),
            E_FAIL
        );
    }

    #[test]
    fn keyframe_request_uses_documented_ulong_and_rejects_read_only_status() {
        use windows::Win32::Foundation::{E_INVALIDARG, S_FALSE, S_OK};
        for status in [S_OK, S_FALSE, E_INVALIDARG] {
            let result = request_keyframe_with(|property, value| {
                assert_eq!(*property, CODECAPI_AVEncVideoForceKeyFrame);
                unsafe {
                    assert_eq!(value.Anonymous.Anonymous.vt, VT_UI4);
                    assert_eq!(value.Anonymous.Anonymous.Anonymous.ulVal, 1);
                }
                status
            });
            assert_eq!(result.is_ok(), status == S_OK);
        }
    }
    #[test]
    fn encoder_binding_preserves_full_luid_and_zero_b_frame_profile_policy() {
        unsafe {
            let _runtime = Runtime::start().unwrap();
            for luid in [
                LUID::default(),
                LUID {
                    LowPart: 0x98765432,
                    HighPart: -1234567,
                },
            ] {
                let attributes = adapter_attributes(luid).unwrap();
                let mut bytes = [0; 8];
                attributes
                    .GetBlob(&MFT_ENUM_ADAPTER_LUID, &mut bytes, None)
                    .unwrap();
                assert_eq!(
                    u32::from_le_bytes(bytes[..4].try_into().unwrap()),
                    luid.LowPart
                );
                assert_eq!(
                    i32::from_le_bytes(bytes[4..].try_into().unwrap()),
                    luid.HighPart
                );
                assert_eq!(attributes.GetCount().unwrap(), 1);
            }
            assert!(variant_is_zero_uint(&uint(0)));
            assert!(!variant_is_zero_uint(&uint(1)));
            assert!(!variant_is_zero_uint(&boolean(false)));
            assert!(!variant_is_zero_uint(&VARIANT::default()));
        }
        assert_eq!(
            profile_for_zero_b_frames(true),
            eAVEncH264VProfile_High.0 as u32
        );
        assert_eq!(
            profile_for_zero_b_frames(false),
            eAVEncH264VProfile_Base.0 as u32
        );
    }
    #[test]
    fn documented_media_types_variants_and_compressed_output_buffers() {
        unsafe {
            let _runtime = Runtime::start().unwrap();
            let video = Video::default();
            let media = media_type(video, &MFVideoFormat_NV12).unwrap();
            assert_eq!(media.GetGUID(&MF_MT_SUBTYPE).unwrap(), MFVideoFormat_NV12);
            assert_eq!(
                media.GetUINT64(&MF_MT_FRAME_SIZE).unwrap(),
                (u64::from(video.width) << 32) | u64::from(video.height)
            );
            assert_eq!(
                media.GetUINT64(&MF_MT_FRAME_RATE).unwrap(),
                (60u64 << 32) | 1
            );
            assert_eq!(
                media.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap(),
                MFNominalRange_16_235.0 as u32
            );
            assert_eq!(
                media.GetUINT32(&MF_MT_YUV_MATRIX).unwrap(),
                MFVideoTransferMatrix_BT709.0 as u32
            );
            let integer = uint(123);
            assert_eq!(integer.Anonymous.Anonymous.vt, VT_UI4);
            assert_eq!(integer.Anonymous.Anonymous.Anonymous.ulVal, 123);
            for value in [false, true] {
                let variant = boolean(value);
                assert_eq!(variant.Anonymous.Anonymous.vt, VT_BOOL);
                assert_eq!(
                    variant.Anonymous.Anonymous.Anonymous.boolVal.as_bool(),
                    value
                );
            }
            assert!(output_sample(MFT_OUTPUT_STREAM_INFO {
                dwFlags: MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32,
                ..Default::default()
            })
            .unwrap()
            .is_none());
            for alignment in [0, 16, 64] {
                let sample = output_sample(MFT_OUTPUT_STREAM_INFO {
                    cbSize: 32,
                    cbAlignment: alignment,
                    ..Default::default()
                })
                .unwrap()
                .unwrap();
                assert!(encoded_bytes(&sample).is_err()); // Empty output must not become a raw null/zero-length slice.
                let buffer = sample.GetBufferByIndex(0).unwrap();
                let mut bytes = std::ptr::null_mut();
                buffer.Lock(&mut bytes, None, None).unwrap();
                std::ptr::copy_nonoverlapping(b"synthetic H264".as_ptr(), bytes, 14);
                buffer.Unlock().unwrap();
                buffer.SetCurrentLength(14).unwrap();
                assert_eq!(encoded_bytes(&sample).unwrap(), b"synthetic H264");
            }
            assert!(output_sample(MFT_OUTPUT_STREAM_INFO {
                cbSize: crate::protocol::MAX_FRAME as u32 + 1,
                ..Default::default()
            })
            .is_err());
            assert!(output_sample(MFT_OUTPUT_STREAM_INFO {
                cbSize: 8,
                cbAlignment: 3,
                ..Default::default()
            })
            .is_err());
            let empty = MFCreateSample().unwrap();
            assert!(encoded_bytes(&empty).is_err());
            let mut list = Activations {
                list: std::ptr::null_mut(),
                count: 0,
            };
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT,
                None,
                None,
                &mut list.list,
                &mut list.count,
            )
            .unwrap();
            assert!(list.count == 0 || !list.list.is_null());
            drop(list);
        }
        assert!(Capture::open(Video {
            width: 0,
            ..Video::default()
        })
        .is_err());
    }
    #[test]
    fn real_media_foundation_callbacks_preserve_late_events_and_error_status() {
        unsafe {
            let _runtime = Runtime::start().unwrap();
            let session = MFCreateMediaSession(None).unwrap();
            let generator: IMFMediaEventGenerator = session.cast().unwrap();
            let mut pump = EventPump::new(generator.clone());
            assert_eq!(
                pump.callback
                    .GetParameters(&mut 0, &mut 0)
                    .unwrap_err()
                    .code(),
                windows::Win32::Foundation::E_NOTIMPL
            );
            assert!(pump.wait(Duration::from_millis(5)).is_err());
            generator
                .QueueEvent(
                    METransformNeedInput.0 as u32,
                    &GUID::zeroed(),
                    windows::Win32::Foundation::S_OK,
                    std::ptr::null(),
                )
                .unwrap();
            assert_eq!(
                pump.wait(Duration::from_secs(2)).unwrap(),
                METransformNeedInput.0 as u32
            );
            generator
                .QueueEvent(
                    MEError.0 as u32,
                    &GUID::zeroed(),
                    windows::Win32::Foundation::E_FAIL,
                    std::ptr::null(),
                )
                .unwrap();
            assert!(pump.wait(Duration::from_secs(2)).is_err());
            session.Shutdown().unwrap();
            assert!(pump.wait(Duration::from_millis(5)).is_err());
        }
    }
}
