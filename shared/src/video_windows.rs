//! GPU session lifecycle and DXGI presentation. Each product supplies its own decoder.
//! COM and all GPU objects are created, used and released on one worker thread.
use crate::connection_settings::PresentationMode;
use crate::video_output::{Frame, NativeOperation, Queue, Snapshot};
use std::{
    mem::ManuallyDrop,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use windows::{
    core::Interface,
    Win32::{
        Foundation::{CloseHandle, HANDLE, HMODULE, HWND, RECT, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Graphics::{
            Direct3D::*,
            Direct3D10::ID3D10Multithread,
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
        Media::MediaFoundation::*,
        System::{
            Com::*,
            Threading::{
                CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
            },
            Variant::*,
        },
    },
};

#[derive(Debug)]
struct Failure {
    stage: &'static str,
    hresult: Option<String>,
}
type Result<T> = std::result::Result<T, Failure>;
fn api<T>(stage: &'static str, value: windows::core::Result<T>) -> Result<T> {
    value.map_err(|e| Failure {
        stage,
        hresult: Some(format!("0x{:08X}", e.code().0 as u32)),
    })
}
fn unavailable(stage: &'static str) -> Failure {
    Failure {
        stage,
        hresult: None,
    }
}

// Public MFT discovery, not a hard-coded codec-extension DLL/CLSID.
unsafe fn create_decoder(
    codec: crate::video_stream::Codec,
    ten_bit: bool,
    full_chroma: bool,
) -> Result<IMFTransform> {
    if codec == crate::video_stream::Codec::H264 {
        return api(
            "video-decoder-create",
            CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER),
        );
    }
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: if codec == crate::video_stream::Codec::Av1 {
            MFVideoFormat_AV1
        } else {
            MFVideoFormat_HEVC
        },
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: if full_chroma && ten_bit {
            MFVideoFormat_Y410
        } else if full_chroma {
            MFVideoFormat_AYUV
        } else if ten_bit {
            MFVideoFormat_P010
        } else {
            MFVideoFormat_NV12
        },
    };
    let missing = if codec == crate::video_stream::Codec::Av1 {
        "video-av1-unavailable"
    } else {
        "video-hevc-unavailable"
    };
    let mut list = std::ptr::null_mut();
    let mut count = 0;
    api(
        "video-decoder-enumeration",
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        ),
    )?;
    if list.is_null() {
        return Err(unavailable(missing));
    }
    let mut found = None;
    for index in 0..count {
        let activation = std::ptr::read(list.add(index as usize));
        if found.is_none() {
            if let Some(activation) = &activation {
                if let Ok(decoder) = activation.ActivateObject::<IMFTransform>() {
                    if decoder
                        .GetAttributes()
                        .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE))
                        .is_ok_and(|v| v != 0)
                    {
                        found = Some(decoder);
                    }
                }
            }
        }
        drop(activation);
    }
    CoTaskMemFree(Some(list.cast()));
    found.ok_or_else(|| unavailable(missing))
}

/// Check installed synchronous D3D11-aware decoder and selected GPU's Main/NV12
/// profile before advertising HEVC. This is capability, not a decoding guarantee.
pub fn hevc_available(preferred_gpu: Option<&crate::connection_settings::GpuPreference>) -> bool {
    unsafe {
        let probe = || -> Result<()> {
            let _runtime = Runtime::start()?;
            let (device, _context) = create_device(preferred_gpu)?;
            let video: ID3D11VideoDevice = api("video-hevc-device", device.cast())?;
            if !api(
                "video-hevc-profile",
                video.CheckVideoDecoderFormat(
                    &D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
                    DXGI_FORMAT_NV12,
                ),
            )?
            .as_bool()
            {
                return Err(unavailable("video-hevc-profile-unavailable"));
            }
            let _decoder = create_decoder(crate::video_stream::Codec::Hevc, false, false)?;
            Ok(())
        };
        probe().is_ok()
    }
}

/// Main 10 is advertised only with a D3D11-aware P010 decoder and GPU conversion.
pub fn hevc_ten_bit_available(
    preferred_gpu: Option<&crate::connection_settings::GpuPreference>,
) -> bool {
    unsafe {
        (|| -> Result<()> {
            let _runtime = Runtime::start()?;
            let (device, _) = create_device(preferred_gpu)?;
            let video: ID3D11VideoDevice = api("video-main10-device", device.cast())?;
            if !api(
                "video-main10-profile",
                video.CheckVideoDecoderFormat(
                    &D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10,
                    DXGI_FORMAT_P010,
                ),
            )?
            .as_bool()
            {
                return Err(unavailable("video-main10-unavailable"));
            }
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: 1920,
                InputHeight: 1080,
                OutputWidth: 1920,
                OutputHeight: 1080,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = api(
                "video-main10-processor",
                video.CreateVideoProcessorEnumerator(&desc),
            )?;
            if api(
                "video-main10-input-format",
                enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_P010),
            )? & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32
                == 0
            {
                return Err(unavailable("video-main10-input-unavailable"));
            }
            let _decoder = create_decoder(crate::video_stream::Codec::Hevc, true, false)?;
            Ok(())
        })()
        .is_ok()
    }
}

/// Resolve Automatic through the same D3D11 device selection as live video.
/// Used once per settings window, never on the frame path.
pub fn video_gpu_vendor(
    preferred_gpu: Option<&crate::connection_settings::GpuPreference>,
) -> Option<u32> {
    unsafe {
        let (device, _) = create_device(preferred_gpu).ok()?;
        let dxgi: IDXGIDevice = device.cast().ok()?;
        Some(dxgi.GetAdapter().ok()?.GetDesc().ok()?.VendorId)
    }
}

/// Packed AYUV/Y410 decoder surfaces and the existing processor input are both
/// required. No MF/NV12 conversion can preserve 4:4:4 chroma.
pub fn hevc_444_available(
    preferred_gpu: Option<&crate::connection_settings::GpuPreference>,
    ten_bit: bool,
) -> bool {
    #[cfg(not(feature = "vendor-video"))]
    {
        let _ = (preferred_gpu, ten_bit);
        false
    }
    #[cfg(feature = "vendor-video")]
    unsafe {
        if ten_bit && !hevc_444_available(preferred_gpu, false) {
            return false;
        }
        let result = (|| -> Result<()> {
            let _runtime = Runtime::start()?;
            let (device, _) = create_device(preferred_gpu)?;
            let dxgi: IDXGIDevice = api("video-444-adapter", device.cast())?;
            let adapter = api("video-444-adapter", dxgi.GetAdapter())?;
            if !crate::gpu_windows::full_chroma_vendor_allowed(
                api("video-444-adapter", adapter.GetDesc())?.VendorId,
            ) {
                return Err(unavailable("video-444-vendor-unavailable"));
            }
            let format = if ten_bit {
                DXGI_FORMAT_Y410
            } else {
                DXGI_FORMAT_AYUV
            };
            let profile = if ten_bit {
                D3D12_VIDEO_DECODE_PROFILE_HEVC_MAIN10_444
            } else {
                D3D12_VIDEO_DECODE_PROFILE_HEVC_MAIN_444
            };
            let video: ID3D11VideoDevice = api("video-444-device", device.cast())?;
            if !api(
                "video-444-profile",
                video.CheckVideoDecoderFormat(&profile, format),
            )?
            .as_bool()
            {
                return Err(unavailable("video-444-unavailable"));
            }
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: 1920,
                InputHeight: 1080,
                OutputWidth: 1920,
                OutputHeight: 1080,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let processor = api(
                "video-444-processor",
                video.CreateVideoProcessorEnumerator(&desc),
            )?;
            if api(
                "video-444-input",
                processor.CheckVideoProcessorFormat(format),
            )? & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32
                == 0
            {
                return Err(unavailable("video-444-input-unavailable"));
            }
            if ten_bit
                && !supports_rgb10(
                    &device,
                    &processor,
                    crate::video_color::processor_color(Some(1), Some(1)),
                    format,
                )
            {
                return Err(unavailable("video-444-rgb10-unavailable"));
            }
            Ok(())
        })();
        if let Err(error) = &result {
            crate::event_log::record(
                "INFO",
                "video_chroma_444_unavailable",
                serde_json::json!({"stage":error.stage,"hresult":error.hresult,"bit_depth":if ten_bit {10} else {8}}),
            );
        }
        result.is_ok()
    }
}

// Validate decoder surfaces before creating a processor view. AYUV is the
// packed 8-bit 4:4:4 path; it uses the same conversion/output pass as NV12.
fn validate_processor_texture(
    desc: &D3D11_TEXTURE2D_DESC,
    subresource: u32,
    visible: (u32, u32),
) -> Result<()> {
    if !matches!(
        desc.Format,
        DXGI_FORMAT_NV12 | DXGI_FORMAT_P010 | DXGI_FORMAT_AYUV | DXGI_FORMAT_Y410
    ) || desc.MipLevels != 1
        || desc.ArraySize == 0
        || subresource >= desc.ArraySize
        || visible.0 > desc.Width
        || visible.1 > desc.Height
    {
        return Err(unavailable("video-output-texture-layout"));
    }
    Ok(())
}

// A queue wake can interrupt the DXGI wait: never hold up new decode work
// waiting for the monitor. The Arc keeps this handle alive for every waiter.
struct WorkerWake(HANDLE);
#[derive(Debug, PartialEq, Eq)]
enum DisplayWake {
    Input,
    Display,
    Timeout,
}
// SAFETY: Win32 event operations are thread-safe; the final Arc owns CloseHandle.
unsafe impl Send for WorkerWake {}
unsafe impl Sync for WorkerWake {}
impl WorkerWake {
    fn create() -> Option<Self> {
        unsafe { CreateEventW(None, true, false, None).ok().map(Self) }
    }
    fn notify(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
    fn arm(&self) -> bool {
        unsafe { ResetEvent(self.0).is_ok() }
    }
    unsafe fn wait(
        &self,
        display: HANDLE,
        budget: Option<Duration>,
    ) -> windows::core::Result<DisplayWake> {
        // Queue first: if both are ready, service input and let poll_slot take
        // the DXGI signal later. Auto-reset DXGI signals must be consumed once.
        let timeout = budget.map_or(100, |d| d.as_nanos().div_ceil(1_000_000).min(100) as u32);
        let status = WaitForMultipleObjects(&[self.0, display], false, timeout);
        if status == WAIT_OBJECT_0 {
            Ok(DisplayWake::Input)
        } else if status == WAIT_TIMEOUT {
            Ok(DisplayWake::Timeout)
        } else if status.0 == WAIT_OBJECT_0.0 + 1 {
            Ok(DisplayWake::Display)
        } else {
            Err(windows::core::Error::from_thread())
        }
    }
}
impl Drop for WorkerWake {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn compact_wait_samples() {
    let mut sample = crate::video_output::SampleTime::default();
    sample.record(Duration::from_millis(5));
    assert_eq!((sample.count, sample.latest_ms), (1, 5.));
}
// The session receiver rejects deltas until a fresh key after a false
// return. Queue pressure invalidates compressed references only. Keep the
// worker and any in-flight initialization alive, including the first feed.
#[cfg(evoparseq_product)]
fn av1_backlog(q: &mut Queue, bytes: usize, key: bool) -> bool {
    use crate::video_output::{MAX_BYTES, MAX_FRAMES};
    if q.report.codec != Some(crate::video_stream::Codec::Av1)
        || q.stopped
        || q.report.failure_stage.is_some()
    {
        return false;
    }
    if q.av1_deferred_refresh {
        q.report.frames_dropped = q.report.frames_dropped.saturating_add(1);
        return true;
    }
    if q.report.queue_depth >= MAX_FRAMES || q.report.queue_bytes.saturating_add(bytes) > MAX_BYTES
    {
        crate::event_log::record(
            "WARN",
            "av1_queue_resync",
            serde_json::json!({
                "depth":q.report.queue_depth,"bytes":q.report.queue_bytes,
                "first_output_pending":q.report.frames_decoded==0,"incoming_key":key
            }),
        );
        if q.report.frames_decoded == 0 && q.report.queue_depth > 0 {
            // Let the first feed finish against the intact queue. The worker
            // will request a fresh chain once, even on a static desktop.
            q.av1_deferred_refresh = true;
            q.report.frames_dropped = q.report.frames_dropped.saturating_add(1);
            return true;
        }
        q.clear();
        q.report.waiting_for_idr = true;
    }
    if !key && q.report.waiting_for_idr {
        q.report.frames_dropped = q.report.frames_dropped.saturating_add(1);
        return true;
    }
    false
}
#[cfg(evoparseq_product)]
fn finish_av1_backlog(q: &mut Queue) -> bool {
    if !q.av1_deferred_refresh {
        return false;
    }
    q.clear();
    q.report.waiting_for_idr = true;
    true
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn av1_pressure_keeps_the_decoder_and_waits_for_a_fresh_key() {
    use crate::video_output::{MAX_BYTES, MAX_FRAMES};
    use crate::video_stream::Codec::Av1;
    let mut q = Queue::default();
    assert!(!av1_backlog(&mut q, 10, true));
    q.begin_native_call(NativeOperation::Setup, Instant::now());
    for i in 0..MAX_FRAMES {
        assert!(q.submit_codec(vec![1], i == 0, i == 0, i as i64, Av1));
    }
    for i in 0..(5 * MAX_FRAMES) {
        assert!(av1_backlog(&mut q, 2, i % MAX_FRAMES == 0));
        assert!(q.av1_deferred_refresh);
        assert_eq!(q.report.queue_depth, MAX_FRAMES);
    }
    assert!(q.pop().unwrap().idr);
    assert!(finish_av1_backlog(&mut q));
    assert!(!finish_av1_backlog(&mut q));
    assert_eq!(q.report.queue_depth, 0);
    q.report.frames_decoded = 1;
    for _ in 0..5 {
        for i in 0..MAX_FRAMES {
            assert!(!av1_backlog(&mut q, 1, i == 0));
            assert!(q.submit_codec(vec![1], i == 0, i == 0, i as i64, Av1));
        }
        assert!(av1_backlog(&mut q, 2, false));
        assert_eq!(q.report.queue_depth, 0);
        assert!(av1_backlog(&mut q, 1, false));
        assert!(q.report.failure_stage.is_none());
        assert_eq!(q.reset_generation, 0);
        assert!(!q.report.recovering);
    }
    q.finish_native_call(Instant::now());
    assert!(q.submit_codec(vec![3], true, true, 0, Av1));
    assert!(!av1_backlog(&mut q, MAX_BYTES, true));
    assert_eq!(q.report.queue_depth, 0);
    assert!(q.submit_codec(vec![4], true, true, 1, Av1));
    assert_eq!(q.pop().unwrap().bytes, [4]);
    assert!(!q.report.waiting_for_idr);
}
type WorkerState = (Mutex<Queue>, Condvar, Option<WorkerWake>);
type Shared = Arc<WorkerState>;
static PREVIOUS_WORKER: Mutex<[Option<std::sync::Weak<WorkerState>>; 3]> =
    Mutex::new([None, None, None]);
// A timed-out driver may still own GPU objects. Do not create an unbounded
// succession of replacement workers in this process; restarting clears this.
static NATIVE_STALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn check_native(q: &mut Queue, now: Instant) {
    q.check_native_call(now);
    if q.native_stalled {
        NATIVE_STALLED.store(true, std::sync::atomic::Ordering::Release);
    }
}

fn previous_worker_busy(previous: &Option<std::sync::Weak<WorkerState>>) -> bool {
    previous
        .as_ref()
        .and_then(std::sync::Weak::upgrade)
        .is_some_and(|old| {
            let mut q = old.0.lock().unwrap_or_else(|e| e.into_inner());
            check_native(&mut q, Instant::now());
            !q.report.worker_finished
        })
}

#[cfg(test)]
mod display_worker_tests {
    use super::*;
    #[test]
    fn a_live_stream_blocks_only_its_own_replacement_until_finished() {
        let first = Arc::new((Mutex::new(Queue::default()), Condvar::new(), None));
        let second = Arc::new((Mutex::new(Queue::default()), Condvar::new(), None));
        let mut slots = [None, None, None];
        slots[0] = Some(Arc::downgrade(&first));
        assert!(previous_worker_busy(&slots[0]));
        assert!(!previous_worker_busy(&slots[1]));
        assert!(!previous_worker_busy(&slots[2]));
        slots[1] = Some(Arc::downgrade(&second));
        first.0.lock().unwrap().report.worker_finished = true;
        assert!(!previous_worker_busy(&slots[0]));
        assert!(previous_worker_busy(&slots[1]));
        drop(second);
        assert!(!previous_worker_busy(&slots[1]));
    }
}

#[derive(Default)]
struct NativeRelease(Option<Shared>);
impl Drop for NativeRelease {
    fn drop(&mut self) {
        if let Some(shared) = &self.0 {
            let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            q.finish_native_call(Instant::now());
            check_native(&mut q, Instant::now());
        }
    }
}
pub struct Pipeline {
    shared: Shared,
    started: Instant,
    window: Arc<crate::window::Window>,
    surface_generation: u64,
}
impl Pipeline {
    pub fn start(
        window: Arc<crate::window::Window>,
        policy: crate::video_output::DisplayCatchUpPolicy,
    ) -> Self {
        let surface_generation = window.begin_video();
        let surface_window = window.clone();
        let presentation_mode = window.presentation_mode();
        #[cfg(evoparseq_product)]
        let compute = window
            .panel
            .video
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|live| live.video.evohevc);
        #[cfg(not(evoparseq_product))]
        let compute = false;
        let wake = (presentation_mode.low_latency() || compute)
            .then(WorkerWake::create)
            .flatten();
        let mut queue = Queue::with_display_policy(policy);
        if window.uses_reference_recovery_queue() {
            queue.use_drop_newest_policy();
        }
        let shared = Arc::new((Mutex::new(queue), Condvar::new(), wake));
        shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .report
            .enabled = true;
        let state = shared.clone();
        let error_state = shared.clone();
        let preferred_gpu = window.video_gpu();
        let mut workers = PREVIOUS_WORKER.lock().unwrap_or_else(|e| e.into_inner());
        let previous = &mut workers[window
            .display_stream
            .load(std::sync::atomic::Ordering::Acquire)];
        let busy = previous_worker_busy(previous);
        let spawned = if NATIVE_STALLED.load(std::sync::atomic::Ordering::Acquire) || busy {
            let mut q = error_state.0.lock().unwrap_or_else(|e| e.into_inner());
            q.fail(
                if busy && !NATIVE_STALLED.load(std::sync::atomic::Ordering::Acquire) {
                    "video-native-previous-worker-still-running"
                } else {
                    "video-native-backend-retired-restart-required"
                },
                None,
            );
            Err(std::io::Error::other("video backend retired"))
        } else {
            *previous = Some(Arc::downgrade(&state));
            std::thread::Builder::new()
                .name("native-video-d3d11".into())
                .spawn(move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run(
                            &state,
                            &window,
                            false,
                            preferred_gpu.as_ref(),
                            surface_generation,
                            presentation_mode,
                        )
                    }));
                    let mut q = state.0.lock().unwrap_or_else(|e| e.into_inner());
                    q.finish_native_call(Instant::now());
                    check_native(&mut q, Instant::now());
                    match outcome {
                        Ok(Err(failure)) => q.fail(failure.stage, failure.hresult),
                        Err(_) => q.fail("video-worker-panic", None),
                        Ok(Ok(())) => {}
                    }
                    q.stopped = true;
                    // A retired pipeline must release its reuse pool even while
                    // an attempt owner still holds the final statistics snapshot.
                    q.clear();
                    q.report.worker_finished = true;
                    q.report.resources_released = true;
                    window.finish_video(surface_generation);
                    *window
                        .video_report
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(q.report.clone());
                })
        };
        drop(workers);
        if spawned.is_err() {
            let mut q = error_state.0.lock().unwrap_or_else(|e| e.into_inner());
            q.fail("video-worker-start", None);
            q.stopped = true;
            q.report.worker_finished = true;
            q.report.resources_released = true;
        }
        Self {
            shared,
            started: Instant::now(),
            window: surface_window,
            surface_generation,
        }
    }
    pub fn submit(&self, bytes: &[u8], info: crate::video_stream::PacketInfo) -> bool {
        self.submit_at(bytes, info, None)
    }
    pub fn submit_oriented(
        &self,
        bytes: &[u8],
        info: crate::video_stream::PacketInfo,
        _rotation: u8,
    ) -> bool {
        self.submit_scheduled(bytes, info, _rotation, None)
    }
    pub fn submit_at(
        &self,
        bytes: &[u8],
        info: crate::video_stream::PacketInfo,
        at: Option<Instant>,
    ) -> bool {
        self.submit_scheduled(bytes, info, 0, at)
    }
    fn submit_scheduled(
        &self,
        bytes: &[u8],
        info: crate::video_stream::PacketInfo,
        _rotation: u8,
        at: Option<Instant>,
    ) -> bool {
        let now = Instant::now();
        let timestamp =
            i64::try_from(now.duration_since(self.started).as_nanos() / 100).unwrap_or(i64::MAX);
        let (mut buffer, generation) = {
            let mut q = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            check_native(&mut q, now);
            if q.stopped || q.report.failure_stage.is_some() {
                q.report.frames_dropped = q.report.frames_dropped.saturating_add(1);
                return false;
            }
            (q.take_buffer(), q.reset_generation)
        };
        buffer.clear();
        buffer.extend_from_slice(bytes);
        let accepted = {
            let mut q = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            if q.reset_generation != generation {
                q.recycle(buffer);
                false
            } else {
                #[cfg(evoparseq_product)]
                if info.codec == crate::video_stream::Codec::Av1
                    && av1_backlog(&mut q, buffer.len(), info.idr)
                {
                    q.recycle(buffer);
                    // Suppress repeated feedback until the worker is ready.
                    return q.av1_deferred_refresh;
                }
                let accepted =
                    q.submit_codec(buffer, info.idr, info.parameters, timestamp, info.codec);

                if accepted {
                    q.set_last_packet(_rotation, info.picture);
                    if cfg!(evoparseq_product) && info.codec == crate::video_stream::Codec::Av1 {
                        q.schedule_av1(at);
                    } else if cfg!(evoparseq_product) && !q.compute_playout {
                        q.schedule_native(at);
                    } else {
                        q.schedule_last(at);
                    }
                }
                accepted
            }
        };
        self.shared.1.notify_one();
        if let Some(wake) = &self.shared.2 {
            wake.notify();
        }
        accepted
    }
    /// Called only at an explicit encoder-generation boundary. The worker
    /// owns GPU teardown; the network consumer never touches a decoded frame.
    pub fn encoder_rebuilt(&self) {
        self.shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .encoder_rebuilt(Instant::now());
        self.shared.1.notify_one();
        if let Some(wake) = &self.shared.2 {
            wake.notify();
        }
    }
    pub fn take_keyframe_request(&self) -> Option<(u64, bool)> {
        let mut q = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        check_native(&mut q, now);
        q.take_keyframe_request(now)
            .map(|_| (q.reset_generation, q.mf_420_fallback))
    }
    pub fn recovery_request_failed(&self, generation: u64) {
        self.shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .request_failed(generation);
        self.shared.1.notify_one();
        if let Some(wake) = &self.shared.2 {
            wake.notify();
        }
    }
    pub fn snapshot(&self) -> Snapshot {
        let mut q = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        check_native(&mut q, Instant::now());
        q.report.clone()
    }
    pub fn native_failure(&self) -> Option<&'static str> {
        self.failure()
            .filter(|stage| stage.starts_with("video-native-"))
    }
    pub(crate) fn failure(&self) -> Option<&'static str> {
        let mut q = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        check_native(&mut q, Instant::now());
        q.report.failure_stage
    }
    pub fn stop(&self) {
        self.window.finish_video(self.surface_generation);
        self.shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stopped = true;
        self.shared.1.notify_all();
        if let Some(wake) = &self.shared.2 {
            wake.notify();
        }
    }
}
impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

// A second backend may supply a compatible original surface. Never relax the direct requirement.
fn open_output<T, E>(
    direct: bool,
    vendor: bool,
    mf_surface: bool,
    mut create: impl FnMut(bool, bool) -> std::result::Result<T, E>,
) -> std::result::Result<T, E> {
    let first = create(vendor && !mf_surface, direct);
    if cfg!(evoparseq_product) && direct && vendor && !mf_surface && first.is_err() {
        create(false, true)
    } else {
        first
    }
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn direct_open_retries_only_the_failed_request() {
    for vendor in [true, false] {
        for mf in [true, false] {
            for requested in [true, false] {
                for fail in [true, false] {
                    let mut attempts = Vec::new();
                    let retry = requested && vendor && !mf && fail;
                    let result = open_output(requested, vendor, mf, |v, d| {
                        attempts.push((v, d));
                        if fail && attempts.len() == 1 {
                            Err(1)
                        } else {
                            Ok(())
                        }
                    });
                    assert_eq!(attempts[0], (vendor && !mf, requested));
                    if retry {
                        assert_eq!(attempts[1], (false, true));
                        assert_eq!(attempts.len(), 2);
                    } else {
                        assert_eq!(attempts.len(), 1);
                    }
                    assert_eq!(result.is_err(), fail && !retry);
                }
            }
        }
    }
    let failure: std::result::Result<(), _> =
        open_output(true, true, false, |_, direct| Err(direct));
    assert_eq!(failure, Err(true));
}
fn update(shared: &Shared, f: impl FnOnce(&mut Snapshot)) {
    f(&mut shared.0.lock().unwrap_or_else(|e| e.into_inner()).report);
}
fn publish_report(shared: &Shared, window: &crate::window::Window) {
    let report = shared
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .report
        .clone();
    *window
        .video_report
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(report);
}
fn wants_retry(low_latency: bool, no_output: bool, deferred: bool, due: bool) -> bool {
    if deferred {
        !due
    } else {
        low_latency && no_output
    }
}
#[test]
fn retry_does_not_displace_due_pictures() {
    for low in [false, true] {
        assert!(wants_retry(low, false, true, false));
        assert!(!wants_retry(low, false, true, true));
        assert!(!wants_retry(low, true, true, true));
        assert!(!wants_retry(low, false, false, false));
        assert_eq!(wants_retry(low, true, false, false), low);
    }
}
fn record_retry(
    shared: &Shared,
    result: Option<Presentation>,
    after_cabac: bool,
    ready: impl FnOnce(),
) -> bool {
    match result {
        Some(Presentation::Presented) => {
            update(shared, |s| {
                s.frames_presented = s.frames_presented.saturating_add(1);
                s.post_cabac_presents += u64::from(after_cabac);
            });
            ready();
            true
        }
        Some(Presentation::NotVisible) => {
            update(shared, |s| s.presentations_not_visible += 1);
            true
        }
        _ => false,
    }
}
fn display_backlog(shared: &Shared) -> bool {
    shared
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .compute_display_backlog(Instant::now())
}
fn retry_before_feed(shared: &Shared, frame: Option<&Frame>) -> bool {
    frame.is_none_or(|f| f.picture && !f.idr && !display_backlog(shared))
}
#[cfg(evoparseq_product)]
fn retry_after_work(shared: &Shared, frame: &Frame) -> bool {
    can_finish_previous(frame, Instant::now()) && !display_backlog(shared)
}
#[cfg(evoparseq_product)]
fn can_finish_previous(frame: &Frame, now: Instant) -> bool {
    // Native AV1 has already finished reconstruction at this point. Only
    // retry the existing backbuffer with DO_NOT_WAIT and playout slack.
    // Keep the longer reserve for paths with outstanding reconstruction.
    let reserve = if frame.codec == crate::video_stream::Codec::Av1 && frame.picture {
        Duration::from_millis(2)
    } else {
        Duration::from_millis(5)
    };
    !frame.idr
        && frame
            .present_at
            .is_some_and(|at| at.saturating_duration_since(now) >= reserve)
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn av1_retry_needs_slack_and_never_precedes_random_access() {
    use crate::video_stream::Codec;
    let now = Instant::now();
    let mut q = Queue::default();
    assert!(q.submit_codec(vec![1], true, true, 0, Codec::Av1));
    let mut frame = q.pop().unwrap();
    frame.present_at = Some(now + Duration::from_millis(2));
    assert!(!can_finish_previous(&frame, now));
    frame.idr = false;
    frame.picture = true;
    assert!(can_finish_previous(&frame, now));
    assert!(!can_finish_previous(&frame, now + Duration::from_micros(1)));
    frame.picture = false;
    assert!(!can_finish_previous(&frame, now));
    frame.picture = true;
    frame.codec = Codec::Hevc;
    assert!(!can_finish_previous(&frame, now));
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn post_cabac_retry_respects_latency_and_random_access() {
    let now = Instant::now();
    let mut q = Queue::default();
    assert!(q.submit(&[1], true, false, 0));
    let mut frame = q.pop().unwrap();
    frame.present_at = Some(now + Duration::from_millis(6));
    assert!(!can_finish_previous(&frame, now));
    frame.idr = false;
    assert!(can_finish_previous(&frame, now));
    assert!(!can_finish_previous(&frame, now + Duration::from_millis(2)));
    frame.present_at = None;
    assert!(!can_finish_previous(&frame, now));
}
fn worker_stopped(shared: &Shared) -> bool {
    shared.0.lock().unwrap_or_else(|e| e.into_inner()).stopped
}
fn run(
    shared: &Shared,
    window: &Arc<crate::window::Window>,
    verify_synthetic_pixels: bool,
    preferred_gpu: Option<&crate::connection_settings::GpuPreference>,
    surface_generation: u64,
    presentation_mode: PresentationMode,
) -> Result<()> {
    let scheduling = crate::media_scheduling::Registration::video();
    update(shared, |s| s.mmcss_registered = scheduling.is_some());
    let mut session: Option<Session> = None;
    #[cfg(evoparseq_product)]
    let mut prepared = {
        let av1 = window
            .panel
            .video
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|live| {
                live.video.codec == evoparseq_core::config::VideoCodec::Av1 && !live.video.evohevc
            });
        prepare_av1(shared, av1 && !verify_synthetic_pixels, || unsafe {
            PreparedAv1::open(preferred_gpu)
        })
    };
    #[cfg(not(evoparseq_product))]
    let mut prepared: Option<PreparedAv1> = None;
    let mut reuse_vsr_session = false;
    let mut vsr_disabled = false;
    let mut headers = Vec::new();
    let mut header_bytes = 0usize;
    let mut generation = 0;
    let mut stream_generation = 0;
    let mut parameters = crate::video_stream::ParameterCache::default();
    let mut awaiting_random_access = true;
    let mut vendor_failed = false;
    let mut vendor_fallback = None;
    let mut zero_failed = false;
    #[cfg(evoparseq_product)]
    let mut try_mf_surface = false;
    #[cfg(not(evoparseq_product))]
    let try_mf_surface = false;
    let mut zero_fallback = None;
    let vsr_quality = window.ai_upscale_quality();
    #[cfg(any(feature = "vendor-video", evoparseq_product))]
    let zero_requested = window.zero_copy() && vsr_quality == 0;
    #[cfg(not(any(feature = "vendor-video", evoparseq_product)))]
    let zero_requested = false;
    loop {
        let retry_display = session.as_ref().is_some_and(Session::has_pending_display);
        let (next_generation, next_stream, frame) = {
            let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            while !q.stopped
                && q.report.failure_stage.is_none()
                && q.reset_generation == generation
                && !window.closing.load(std::sync::atomic::Ordering::Acquire)
            {
                // If audio delays the next decode, the last converted frame
                // can still be displayed on the DXGI signal, without polling.
                let audio_wait = q.decode_wait_for_display(Instant::now(), retry_display);
                if q.report.queue_depth != 0 && audio_wait.is_none() {
                    break;
                }
                #[cfg(evoparseq_product)]
                let waited = audio_wait
                    .filter(|_| crate::event_log::enabled())
                    .map(|_| Instant::now());
                let display_wait = session.as_ref().and_then(Session::pending_wait_handle);
                if let (Some(display), Some(wake)) = (display_wait, &shared.2) {
                    // Reset while holding the queue lock, then release it before
                    // waiting. A producer publishing afterward sets the event;
                    // an already queued frame bypasses this wait altogether.
                    if wake.arm() {
                        drop(q);
                        let waiting = Instant::now();
                        let ready = unsafe { wake.wait(display, audio_wait) };
                        let elapsed = waiting.elapsed();
                        if let Some(renderer) = session.as_mut().and_then(|s| s.renderer.as_mut()) {
                            match ready {
                                Ok(DisplayWake::Display) => renderer.latency_slot = true,
                                Ok(DisplayWake::Input | DisplayWake::Timeout) => {}
                                Err(_) => renderer.disable_queue_control(shared),
                            }
                        }
                        q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                        q.report.local_timing.display_event_wait.record(elapsed);
                        #[cfg(evoparseq_product)]
                        if let Some(at) = waited {
                            q.report.local_timing.audio_wait.record(at.elapsed());
                        }
                        q.check_recovery(Instant::now());
                        break;
                    }
                }
                q = shared
                    .1
                    .wait_timeout(
                        q,
                        audio_wait
                            .unwrap_or(Duration::from_millis(100))
                            .min(Duration::from_millis(if retry_display { 2 } else { 100 })),
                    )
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                #[cfg(evoparseq_product)]
                if let Some(at) = waited {
                    q.report.local_timing.audio_wait.record(at.elapsed());
                }
                q.check_recovery(Instant::now());
                if retry_display {
                    break;
                }
            }
            if q.stopped
                || q.report.failure_stage.is_some()
                || window.closing.load(std::sync::atomic::Ordering::Acquire)
            {
                break;
            }
            (
                q.reset_generation,
                q.stream_generation,
                if retry_display {
                    q.pop_for_display(true)
                } else {
                    q.pop()
                },
            )
        };
        if next_stream != stream_generation {
            stream_generation = next_stream;
            // Old codec headers must never bootstrap a new host encoder.
            parameters = Default::default();
        }
        if next_generation != generation {
            generation = next_generation;
            awaiting_random_access = true;
            let recovery_reason = shared
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .report
                .recovery_reason;
            reuse_vsr_session = session.as_ref().is_some_and(Session::has_vsr)
                && crate::video_output::can_preserve_effect(recovery_reason);
            if reuse_vsr_session {
                let overloaded = shared
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .report
                    .recovery_reason
                    == Some("compressed_queue_full");
                if overloaded {
                    shared
                        .0
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .begin_native_call(NativeOperation::Release, Instant::now());
                    session
                        .as_mut()
                        .unwrap()
                        .renderer
                        .as_mut()
                        .unwrap()
                        .disable_vsr(
                        "VSR disabled after compressed-video backlog; normal rendering retained",
                    );
                    shared
                        .0
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .finish_native_call(Instant::now());
                    if worker_stopped(shared) {
                        return Ok(());
                    }
                    vsr_disabled = true;
                }
            } else {
                session = None;
            }
            headers.clear();
            header_bytes = 0;
            window.set_video_ready_for(surface_generation, false);
            if let Some(bytes) = parameters.bytes() {
                let codec = shared
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .report
                    .codec
                    .ok_or_else(|| unavailable("video-recovery-codec-missing"))?;
                header_bytes = bytes.len();
                headers.push(Frame {
                    present_at: None,
                    rotation: 0,
                    queued_at: Instant::now(),
                    codec,
                    bytes,
                    idr: false,
                    parameters: true,
                    picture: false,
                    timestamp_100ns: 0,
                });
            }
        }
        // Poll once before rotating the reference even if input woke us first.
        // Do not wait, replay across IDRs or spend a slot when already behind.
        if retry_display && retry_before_feed(shared, frame.as_ref()) {
            if let Some(session) = &mut session {
                shared
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .begin_native_call(NativeOperation::Present, Instant::now());
                unsafe {
                    if session.retry_display(shared, window, false)? {
                        publish_report(shared, window);
                    }
                }
                let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                q.finish_native_call(Instant::now());
                if q.stopped {
                    break;
                }
            }
        }
        let Some(mut frame) = frame else {
            continue;
        };
        if reuse_vsr_session {
            let next_hevc = if frame.codec == crate::video_stream::Codec::Hevc {
                crate::video_stream::hevc_configuration(&frame.bytes)
                    .or_else(|| session.as_ref().and_then(|s| s.hevc))
            } else {
                None
            };
            let reused = unsafe {
                session.as_mut().unwrap().reset_preserving_renderer(
                    frame.codec,
                    next_hevc,
                    frame.rotation,
                    shared,
                )?
            };
            if worker_stopped(shared) {
                return Ok(());
            }
            if !reused {
                session = None;
            } else {
                update(shared, |s| s.decoder_initialized = true);
            }
            reuse_vsr_session = false;
        }
        // A display-mode transition retires the decoder through the existing
        // keyframe recovery path. Never mix old and new orientation on outputs.
        if session
            .as_ref()
            .is_some_and(|s| s.rotation != frame.rotation)
        {
            let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            q.recover(Instant::now());
            q.recycle(frame.bytes);
            continue;
        }
        if frame.parameters {
            parameters.observe(&frame.bytes, frame.codec);
            if frame.codec == crate::video_stream::Codec::Hevc {
                if let (Some(previous), Some(next)) = (
                    session.as_ref().and_then(|session| session.hevc),
                    crate::video_stream::hevc_configuration(&frame.bytes),
                ) {
                    if previous != next {
                        // Retire the old GPU pools before feeding the new SPS.
                        // Keep this packet and its IDR: no extra frame copy,
                        // network round trip, or decoder fallback is needed.
                        let preserve = session.as_ref().is_some_and(Session::has_vsr);
                        let reused = preserve
                            && unsafe {
                                session.as_mut().unwrap().reset_preserving_renderer(
                                    frame.codec,
                                    Some(next),
                                    frame.rotation,
                                    shared,
                                )?
                            };
                        if preserve && worker_stopped(shared) {
                            return Ok(());
                        }
                        if !reused {
                            session = None;
                        }
                        awaiting_random_access = true;
                        parameters.retain_hevc_configuration(next);
                        headers.clear();
                        header_bytes = 0;
                        if let Some(bytes) = parameters.bytes() {
                            header_bytes = bytes.len();
                            headers.push(Frame {
                                present_at: None,
                                rotation: frame.rotation,
                                queued_at: Instant::now(),
                                codec: frame.codec,
                                bytes,
                                idr: false,
                                parameters: true,
                                picture: false,
                                timestamp_100ns: 0,
                            });
                        }
                        shared
                            .0
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .begin_format_change(Instant::now(), !frame.idr);
                        window.set_video_ready_for(surface_generation, false);
                        crate::event_log::record(
                            "INFO",
                            "video_format_changed",
                            serde_json::json!({
                                "previous_width":previous.width,"previous_height":previous.height,
                                "width":next.width,"height":next.height,
                                "bit_depth":next.bit_depth,"chroma":next.chroma,
                                "keyframe_in_packet":frame.idr,
                            }),
                        );
                    }
                }
            }
        }
        if awaiting_random_access && !frame.idr {
            // A parameter-bearing packet may also contain delta pictures. Only
            // feed its parameter NALs until this worker actually submits a key,
            // regardless of whether a future key is already in the queue.
            let mut bootstrap = crate::video_stream::ParameterCache::default();
            bootstrap.observe(&frame.bytes, frame.codec);
            let Some(bytes) = bootstrap.bytes() else {
                shared
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .recycle(frame.bytes);
                continue;
            };
            let original = std::mem::replace(&mut frame.bytes, bytes);
            shared
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .recycle(original);
        }
        if session.is_none() {
            let hevc = if frame.codec == crate::video_stream::Codec::Hevc {
                let config = crate::video_stream::hevc_configuration(&frame.bytes).or_else(|| {
                    headers
                        .iter()
                        .find_map(|f| crate::video_stream::hevc_configuration(&f.bytes))
                });
                if config.is_none() {
                    // A separate VPS can precede SPS. Retain compressed headers
                    // until the actual SPS supplies geometry; never guess a size.
                    header_bytes = header_bytes.saturating_add(frame.bytes.len());
                    if headers.len() >= crate::video_output::MAX_FRAMES
                        || header_bytes > crate::video_output::MAX_BYTES
                    {
                        return Err(unavailable("video-hevc-sps-missing"));
                    }
                    headers.push(frame);
                    continue;
                }
                config
            } else {
                None
            };
            shared
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .begin_native_call(NativeOperation::Setup, Instant::now());
            let hwnd = window
                .ensure_video_surface()
                .map_err(|_| unavailable("video-surface-create"))?;
            if !cfg!(evoparseq_product) && vendor_failed && hevc.is_some_and(|h| h.chroma == 3) {
                let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                q.finish_native_call(Instant::now());
                if !q.mf_420_fallback {
                    q.fallback_to_mf_420(
                        Instant::now(),
                        vendor_fallback
                            .as_deref()
                            .unwrap_or("vendor decoder unavailable"),
                    );
                }
                q.recycle(frame.bytes);
                continue;
            }
            #[cfg(evoparseq_product)]
            if zero_requested && frame.rotation != 0 {
                return Err(unavailable("video-zero-copy-unavailable"));
            }
            let setup_started = Instant::now();
            let created = open_output(
                zero_requested && !zero_failed && (cfg!(evoparseq_product) || frame.rotation == 0),
                !vendor_failed && !verify_synthetic_pixels,
                try_mf_surface,
                |vendor, direct| unsafe {
                    Session::create(
                        HWND(hwnd as *mut _),
                        (verify_synthetic_pixels, window.as_ref()),
                        preferred_gpu,
                        (frame.codec, &frame.bytes, prepared.take()),
                        hevc,
                        surface_generation,
                        (vendor, direct, presentation_mode),
                    )
                },
            );
            let mut native = match created {
                Ok(native) => native,
                Err(error)
                    if !cfg!(evoparseq_product)
                        && hevc.is_some_and(|h| h.chroma == 3)
                        && !vendor_failed =>
                {
                    vendor_failed = true;
                    vendor_fallback = Some(format!(
                        "4:4:4 decoder compatibility failure: {}",
                        error.stage
                    ));
                    let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                    q.finish_native_call(Instant::now());
                    q.recycle(frame.bytes);
                    q.fallback_to_mf_420(Instant::now(), vendor_fallback.as_deref().unwrap());
                    continue;
                }
                Err(error) => return Err(error),
            };
            #[cfg(evoparseq_product)]
            if zero_requested && native.direct.is_none() {
                return Err(unavailable("video-zero-copy-unavailable"));
            }
            if !vendor_failed && native.decoder.is_some() && native.fallback.is_some() {
                vendor_failed = true;
                vendor_fallback = native.fallback.clone();
            }
            native._release.0 = Some(shared.clone());
            crate::event_log::record(
                "INFO",
                "video_decoder_selected",
                serde_json::json!({"decoder":native.name(frame.codec),
                    "fallback":native.fallback.is_some() || vendor_fallback.is_some(),
                    "surface_generation":surface_generation}),
            );
            native.rotation = frame.rotation;
            if let Some(renderer) = &mut native.renderer {
                renderer.rotation = frame.rotation;
                #[cfg(evoparseq_product)]
                {
                    renderer.rtx_quality = vsr_quality;
                }
                if vsr_disabled {
                    renderer.vsr_status =
                        Some("Disabled for this connection; normal GPU rendering");
                }
                if !verify_synthetic_pixels && vsr_quality != 0 && !vsr_disabled {
                    shared
                        .0
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .optional_setup(true);
                    let began = Instant::now();
                    unsafe {
                        renderer.configure_vsr(vsr_quality);
                    }
                    // A failed optional effect setup can take time. Do not retry after
                    // every decoder rebuild: that would starve the video queue
                    // and cause a black/flashing image until reconnect.
                    if renderer.vsr.is_none() {
                        vsr_disabled = true;
                    }
                    shared
                        .0
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .optional_setup(false);
                    crate::event_log::record(
                        "INFO",
                        "video_vsr_setup_finished",
                        serde_json::json!({"elapsed_ms":began.elapsed().as_secs_f64()*1000.0,
                            "vendor":renderer.vsr.as_ref().map(|v| v.vendor()),
                            "available":if renderer.vsr.is_some() { None } else { Some(false) }}),
                    );
                }
            }
            #[cfg(not(evoparseq_product))]
            if zero_requested && frame.rotation != 0 {
                native.zero_copy_status =
                    Some("Rotated display uses the normal GPU conversion path".into());
            }
            update(shared, |s| {
                s.local_timing.decoder_setup.record(setup_started.elapsed());
                s.decoder_initialized = true;
                s.low_latency_request_accepted = native.low_latency_request_accepted;
                s.decoder = Some(native.name(frame.codec));
                s.decoder_fallback = if vendor_failed {
                    vendor_fallback.clone().or_else(|| native.fallback.clone())
                } else {
                    native.fallback.clone()
                };
                s.renderer = Some(native.renderer_name());
                #[cfg(evoparseq_product)]
                {
                    s.vrr = crate::video_output::Vrr::windows(
                        window.vrr_requested(),
                        native.direct.is_some(),
                        native.renderer.as_ref().is_some_and(|r| r.allow_tearing),
                    );
                    s.last_direct_submit = None;
                    s.submission_tail = Default::default();
                }
                s.presentation_mode = Some(
                    native
                        .renderer
                        .as_ref()
                        .map_or("Windows-managed (original surfaces)", |renderer| {
                            renderer.timing_status
                        }),
                );
                s.display_rgb_bit_depth = None;
                s.display_output_fallback = None;
                s.adapter = Some(native.adapter_name());
                s.zero_copy_status = if zero_failed {
                    zero_fallback.clone()
                } else {
                    native.zero_copy_status.clone()
                };
            });
            {
                let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                q.finish_native_call(Instant::now());
                if q.stopped {
                    return Ok(());
                }
                #[cfg(evoparseq_product)]
                {
                    q.compute_playout = q.stream_generation == stream_generation
                        && matches!(native.hardware, Some(Hardware::Evo(..)));
                }
            }
            session = Some(native);
        }
        let mut failure = None;
        let mut retry_pending = false;
        for frame in headers.drain(..).chain(std::iter::once(frame)) {
            let feed_started = Instant::now();
            let (decoded_before, output_before) = {
                let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                q.begin_native_call(NativeOperation::Feed, feed_started);
                (
                    q.report.frames_decoded,
                    q.report.local_timing.output_service_ns,
                )
            };
            let result = unsafe { session.as_mut().unwrap().feed(&frame, shared, window) };
            let feed_finished = Instant::now();
            let feed_elapsed = feed_finished.saturating_duration_since(feed_started);
            update(shared, |s| {
                let output_ns = s
                    .local_timing
                    .output_service_ns
                    .saturating_sub(output_before);
                let service_ns = feed_elapsed.as_nanos().saturating_sub(output_ns);
                s.local_timing
                    .decoder_service
                    .record(Duration::from_nanos(service_ns.min(u64::MAX as u128) as u64));
                s.decode_feed_max_us = s
                    .decode_feed_max_us
                    .max(feed_elapsed.as_micros().min(u64::MAX as u128) as u64)
            });
            let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            q.finish_native_call(feed_finished);
            q.recycle(frame.bytes);
            if q.stopped {
                return Ok(());
            }
            if let Err(error) = result {
                q.report.frames_dropped = q.report.frames_dropped.saturating_add(1);
                failure = Some(error);
                break;
            }
            #[cfg(evoparseq_product)]
            if frame.picture && q.reset_generation == generation && finish_av1_backlog(&mut q) {
                awaiting_random_access = true;
                window.panel.av1_resync.notify_one();
                break;
            }
            if frame.idr {
                awaiting_random_access = false;
            }
            if q.reset_generation == generation
                && !awaiting_random_access
                && !(cfg!(evoparseq_product)
                    && frame.codec == crate::video_stream::Codec::Av1
                    && q.report.waiting_for_idr)
                && q.report.frames_decoded > decoded_before
            {
                q.recovered(feed_finished);
            }
            // CABAC and reconstruction submission may have overlapped the
            // DXGI signal. Retry a deferred conversion before publishing the
            // report or arming the next event wait. Never sleep for the slot.
            #[cfg(evoparseq_product)]
            let delayed = session
                .as_ref()
                .and_then(|s| s.renderer.as_ref())
                .is_some_and(|r| r.deferred_compute.is_some());
            #[cfg(not(evoparseq_product))]
            let delayed = false;
            retry_pending = wants_retry(
                presentation_mode.low_latency(),
                q.report.frames_decoded == decoded_before,
                delayed,
                delayed && q.compute_display_backlog(feed_finished),
            ) && q.reset_generation == generation
                && !q.stopped
                && q.report.failure_stage.is_none()
                && !q.should_skip_display();
        }
        header_bytes = 0;
        if let Some(error) = failure {
            #[cfg(evoparseq_product)]
            if matches!(error.stage, "video-av1-damaged" | "video-av1-major") {
                let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                if q.reset_generation != generation {
                    continue;
                }
                q.clear();
                q.report.waiting_for_idr = true;
                awaiting_random_access = true;
                if error.stage == "video-av1-major" {
                    window
                        .panel
                        .av1_major_damage
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                window.panel.av1_damage.notify_one();
                continue;
            }
            let fallback = shared
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .report
                .decoder_fallback
                .is_some();
            crate::event_log::record(
                "WARN",
                "video_decode_or_presentation_error",
                serde_json::json!({
                    "stage":error.stage,"hresult":error.hresult,"surface_generation":surface_generation,
                    "decoder_fallback":fallback,
                }),
            );
            if !matches!(
                error.stage,
                "video-process-input"
                    | "video-process-output"
                    | "video-output-iteration-limit"
                    | "video-vendor-process"
                    | "video-zero-copy-process"
            ) {
                return Err(error);
            }
            #[cfg(evoparseq_product)]
            if error.stage == "video-zero-copy-process"
                && session.as_ref().is_some_and(|s| s.hardware.is_some())
            {
                try_mf_surface = true;
            } else if error.stage == "video-zero-copy-process" {
                return Err(unavailable("video-zero-copy-unavailable"));
            }
            if !cfg!(evoparseq_product) && error.stage == "video-zero-copy-process" {
                zero_failed = true;
                vendor_failed = true;
                vendor_fallback = Some(
                    "Using Media Foundation after original-surface presentation failure".into(),
                );
                zero_fallback = shared
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .report
                    .zero_copy_status
                    .clone();
            }
            if error.stage == "video-vendor-process" {
                vendor_failed = true;
                vendor_fallback = shared
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .report
                    .decoder_fallback
                    .clone();
            }
            let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            if q.reset_generation == generation {
                let recovered = if !cfg!(evoparseq_product)
                    && vendor_failed
                    && session
                        .as_ref()
                        .and_then(|s| s.hevc)
                        .is_some_and(|h| h.chroma == 3)
                {
                    q.fallback_to_mf_420(
                        Instant::now(),
                        vendor_fallback
                            .as_deref()
                            .unwrap_or("vendor decoder failure"),
                    )
                } else {
                    q.recover(Instant::now())
                };
                if !recovered {
                    return Err(error);
                }
            }
            continue;
        }
        // Offer fresh input first: never present an older pending backbuffer
        // ahead of a newer decoded output. Still service pending output when
        // this feed produced no picture, without waiting for an empty queue.
        if retry_pending && session.as_ref().is_some_and(Session::has_pending_display) {
            shared
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .begin_native_call(NativeOperation::Present, Instant::now());
            unsafe {
                session
                    .as_mut()
                    .unwrap()
                    .retry_display(shared, window, false)?;
            }
            let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            q.finish_native_call(Instant::now());
            if q.stopped {
                break;
            }
        }
        publish_report(shared, window);
    }
    // Release the transform before the device manager, renderer and MF runtime.
    drop(session);
    Ok(())
}

#[cfg(evoparseq_product)]
unsafe fn set_av1_geometry(
    media: &IMFMediaType,
    width: u32,
    height: u32,
    fps: u32,
) -> windows::core::Result<()> {
    let pair = |a: u32, b: u32| (u64::from(a) << 32) | u64::from(b);
    media.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
    media.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
    media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
    media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn av1_transform_input_describes_coded_dimensions_before_output_selection() {
    unsafe {
        let _runtime = Runtime::start().unwrap();
        let media = MFCreateMediaType().unwrap();
        for (height, fps) in [(1080, 60), (1082, 120)] {
            set_av1_geometry(&media, 1920, height, fps).unwrap();
            assert_eq!(
                media.GetUINT64(&MF_MT_FRAME_SIZE).unwrap(),
                (1920u64 << 32) | u64::from(height)
            );
            assert_eq!(
                media.GetUINT64(&MF_MT_FRAME_RATE).unwrap(),
                (u64::from(fps) << 32) | 1
            );
            assert_eq!(
                media.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO).unwrap(),
                (1u64 << 32) | 1
            );
            assert_eq!(
                media.GetUINT32(&MF_MT_INTERLACE_MODE).unwrap(),
                MFVideoInterlace_Progressive.0 as u32
            );
        }
    }
}
// Shared by capability probing and the live renderer; adapter selection is identical.
unsafe fn create_device(
    preferred_gpu: Option<&crate::connection_settings::GpuPreference>,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let chosen = if let Some(preferred) = preferred_gpu {
        let mut adapters = api("video-gpu-enumeration", crate::gpu_windows::enumerate())?;
        let identities: Vec<_> = adapters.iter().map(|a| a.preference.clone()).collect();
        let index = crate::gpu_windows::match_index(preferred, &identities).ok_or_else(|| {
            unavailable("video-selected-gpu-unavailable-select-automatic-in-settings")
        })?;
        Some(api(
            "video-gpu-interface",
            adapters.swap_remove(index).handle.cast::<IDXGIAdapter>(),
        )?)
    } else {
        None
    };
    let mut device = None;
    let mut context = None;
    api(
        "video-d3d11-device",
        D3D11CreateDevice(
            chosen.as_ref(),
            if chosen.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            },
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        ),
    )?;
    let device = device.ok_or_else(|| unavailable("video-d3d11-null-device"))?;
    let context = context.ok_or_else(|| unavailable("video-d3d11-null-context"))?;
    Ok((device, context))
}

// Only device-scoped state may precede the first validated random access
// unit. Drop the decoder before its device, and the device before COM.
struct PreparedAv1 {
    device: WarmDevice,
    runtime: Runtime,
}
struct WarmDevice {
    #[cfg(evoparseq_product)]
    intel: Option<Box<crate::vpl_decode::Decoder>>,
    #[cfg(not(evoparseq_product))]
    intel: Option<()>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

#[cfg(evoparseq_product)]
impl PreparedAv1 {
    unsafe fn open(preferred: Option<&crate::connection_settings::GpuPreference>) -> Result<Self> {
        let runtime = Runtime::start()?;
        let (device, context) = create_device(preferred)?;
        let dxgi: IDXGIDevice = api("video-device", device.cast())?;
        let adapter = api("video-adapter", dxgi.GetAdapter())?;
        let intel = if api("video-vendor", adapter.GetDesc())?.VendorId == 0x8086 {
            let protection: ID3D10Multithread = api("video-d3d11-multithread", device.cast())?;
            let _ = protection.SetMultithreadProtected(true);
            crate::vpl_decode::Decoder::open(&device, crate::video_stream::Codec::Av1)
                .ok()
                .map(Box::new)
        } else {
            None
        };
        Ok(Self {
            device: WarmDevice {
                intel,
                device,
                context,
            },
            runtime,
        })
    }
}

#[cfg(any(evoparseq_product, test))]
fn prepare_av1<T>(shared: &Shared, enabled: bool, open: impl FnOnce() -> Result<T>) -> Option<T> {
    if !enabled {
        return None;
    }
    let started = Instant::now();
    {
        let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if q.stopped || q.report.failure_stage.is_some() {
            return None;
        }
        q.begin_native_call(NativeOperation::Setup, started);
    }
    let _guard = NativeRelease(Some(shared.clone()));
    let device = open().ok();
    crate::event_log::record(
        "INFO",
        "video_av1_device_prepare",
        serde_json::json!({"ready":device.is_some(),"elapsed_us":started.elapsed().as_micros() as u64}),
    );
    device
}

#[test]
fn av1_preparation_is_optional_and_never_locks_the_input_queue_during_setup() {
    let shared = Arc::new((Mutex::new(Queue::default()), Condvar::new(), None));
    let skip = || -> Result<u8> { panic!("unexpected setup") };
    assert_eq!(prepare_av1(&shared, false, skip), None);
    assert_eq!(
        prepare_av1(&shared, true, || Err::<u8, _>(unavailable("device"))),
        None
    );
    assert_eq!(
        prepare_av1(&shared, true, || {
            assert!(shared.0.try_lock().is_ok());
            Ok(42)
        }),
        Some(42)
    );
    let mut q = shared.0.lock().unwrap();
    q.check_native_call(Instant::now() + Duration::from_secs(60));
    assert!(!q.native_stalled);
    q.stopped = true;
    drop(q);
    assert_eq!(prepare_av1(&shared, true, skip), None);
}

#[cfg(evoparseq_product)]
fn direct_output<T>(
    requested: bool,
    compute: bool,
    full_chroma: bool,
    synthetic: bool,
    create: impl FnOnce() -> anyhow::Result<T>,
    configure: impl FnOnce() -> Result<()>,
) -> Result<Option<T>> {
    if !requested || compute || full_chroma || synthetic {
        return Ok(None);
    }
    let presenter = create().map_err(|_| unavailable("video-direct-manager"))?;
    configure()?;
    Ok(Some(presenter))
}
#[cfg(evoparseq_product)]
fn request_displayable(output: windows::core::Result<IMFAttributes>) -> Result<()> {
    let attributes = api("video-direct-attributes", output)?;
    // SAFETY: the live transform attributes belong to this decoder thread.
    api("video-direct-allocate", unsafe {
        attributes.SetUINT32(&MF_SA_D3D11_ALLOCATE_DISPLAYABLE_RESOURCES, 1)
    })
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn direct_allocation_is_opt_in_and_only_changes_the_decoder_output() {
    for (enabled, compute, full, probe) in [
        (false, false, false, false),
        (true, true, false, false),
        (true, false, true, false),
        (true, false, false, true),
    ] {
        let skipped =
            direct_output::<()>(enabled, compute, full, probe, || panic!(), || panic!()).unwrap();
        assert!(skipped.is_none());
    }
    let missing = direct_output::<()>(
        true,
        false,
        false,
        false,
        || anyhow::bail!("no presenter"),
        || panic!(),
    )
    .unwrap_err();
    assert_eq!(missing.stage, "video-direct-manager");
    let lease = std::rc::Rc::new(());
    let failure = direct_output(
        true,
        false,
        false,
        false,
        || Ok(lease.clone()),
        || {
            request_displayable(Err(windows::core::Error::from_hresult(
                windows::core::HRESULT(0x80004005u32 as i32),
            )))
        },
    )
    .unwrap_err();
    assert_eq!(failure.stage, "video-direct-attributes");
    assert_eq!(std::rc::Rc::strong_count(&lease), 1);
    // SAFETY: isolated attribute store with matching MF/COM lifetime on this thread.
    unsafe {
        let _runtime = Runtime::start().unwrap();
        let attributes: IMFAttributes = MFCreateMediaType().unwrap().cast().unwrap();
        let key = &MF_SA_D3D11_ALLOCATE_DISPLAYABLE_RESOURCES;
        assert!(attributes.GetUINT32(key).is_err());
        let shown = direct_output(
            true,
            false,
            false,
            false,
            || Ok(7),
            || request_displayable(Ok(attributes.clone())),
        )
        .unwrap();
        assert_eq!(shown, Some(7));
        assert_eq!(attributes.GetUINT32(key).unwrap(), 1);
    }
}
struct Runtime;
impl Runtime {
    unsafe fn start() -> Result<Self> {
        api(
            "video-com-start",
            CoInitializeEx(None, COINIT_MULTITHREADED).ok(),
        )?;
        if let Err(e) = api("video-mf-start", MFStartup(MF_VERSION, MFSTARTUP_FULL)) {
            CoUninitialize();
            return Err(e);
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

#[derive(Clone, Copy)]
struct OutputFormat {
    source: RECT,
    color: u32,
    matrix: Option<u32>,
    nominal: Option<u32>,
}
impl OutputFormat {
    unsafe fn read(media: &IMFMediaType, hdr: bool) -> Result<Self> {
        let size = api("video-output-size", media.GetUINT64(&MF_MT_FRAME_SIZE))?;
        let width = (size >> 32) as u32;
        let height = size as u32;
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(unavailable("video-output-invalid-size"));
        }
        let mut source = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        let mut aperture = [0u8; std::mem::size_of::<MFVideoArea>()];
        let mut aperture_size = 0;
        if media
            .GetBlob(
                &MF_MT_MINIMUM_DISPLAY_APERTURE,
                &mut aperture,
                Some(&mut aperture_size),
            )
            .is_ok()
            && aperture_size as usize == aperture.len()
        {
            let area = std::ptr::read_unaligned(aperture.as_ptr().cast::<MFVideoArea>());
            if area.OffsetX.fract != 0 || area.OffsetY.fract != 0 {
                return Err(unavailable("video-fractional-aperture"));
            }
            let left = i32::from(area.OffsetX.value);
            let top = i32::from(area.OffsetY.value);
            let right = left
                .checked_add(area.Area.cx)
                .ok_or_else(|| unavailable("video-aperture-overflow"))?;
            let bottom = top
                .checked_add(area.Area.cy)
                .ok_or_else(|| unavailable("video-aperture-overflow"))?;
            if left < 0
                || top < 0
                || right <= left
                || bottom <= top
                || right > width as i32
                || bottom > height as i32
            {
                return Err(unavailable("video-invalid-aperture"));
            }
            source = RECT {
                left,
                top,
                right,
                bottom,
            };
        }
        let matrix = media.GetUINT32(&MF_MT_YUV_MATRIX).ok().filter(|v| *v != 0);
        let nominal = media
            .GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)
            .ok()
            .filter(|v| *v != 0);
        if matrix.is_some_and(|v| v > 2 && !(hdr && v == 4)) || nominal.is_some_and(|v| v > 2) {
            return Err(unavailable("video-unsupported-color-space"));
        }
        let color = crate::video_color::processor_color(matrix, nominal);
        Ok(Self {
            source,
            color,
            matrix,
            nominal,
        })
    }
}

// Some AMF AV1 encoders signal the two padding rows in the bitstream.
// Crop only a matching coded aperture, never an already cropped display area.
#[cfg(evoparseq_product)]
fn av1_visible_height(requested_1080: bool, width: u32, height: u32) -> u32 {
    if requested_1080 && (width, height) == (1920, 1082) {
        1080
    } else {
        height
    }
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn av1_crop_preserves_other_resolutions_and_native_apertures() {
    assert_eq!(av1_visible_height(true, 1920, 1082), 1080);
    for (enabled, w, h) in [
        (true, 1920, 1080),
        (false, 1920, 1082),
        (true, 1280, 1082),
        (false, 2560, 1440),
        (true, 1920, 1088),
    ] {
        assert_eq!(av1_visible_height(enabled, w, h), h);
    }
}
#[cfg(evoparseq_product)]
fn open_native<T>(
    vendor: u32,
    allowed: bool,
    amd: impl FnOnce() -> anyhow::Result<T>,
    intel: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<Option<T>> {
    match (allowed, vendor) {
        (true, 0x1002) => amd().map(Some),
        (true, 0x8086) => intel().map(Some),
        _ => Ok(None),
    }
}

#[cfg(all(test, evoparseq_product))]
#[test]
fn decoder_selection_only_probes_matching_vendor_once() {
    let fail = || -> anyhow::Result<u8> { anyhow::bail!("unsupported") };
    let skip = || -> anyhow::Result<u8> { panic!("unexpected probe") };
    assert_eq!(open_native(0x1002, true, || Ok(1), skip).unwrap(), Some(1));
    assert_eq!(open_native(0x8086, true, skip, || Ok(2)).unwrap(), Some(2));
    assert!(open_native(0x1002, true, fail, skip).is_err());
    assert!(open_native(0x8086, true, skip, fail).is_err());
    for (vendor, allowed) in [(0x10de, true), (0, true), (0x1002, false), (0x8086, false)] {
        assert!(open_native(vendor, allowed, skip, skip).unwrap().is_none());
    }
}

#[cfg(evoparseq_product)]
enum Hardware {
    Evo(Box<crate::hevc_compute::Decoder>, &'static str),
    Amd(crate::amf_decode::Decoder),
    Intel(Box<crate::vpl_decode::Decoder>),
}
struct Session {
    #[cfg(evoparseq_product)]
    direct: Option<crate::direct_output::Presenter>,
    #[cfg(evoparseq_product)]
    hardware: Option<Hardware>,
    hevc: Option<crate::video_stream::HevcConfiguration>,
    rotation: u8,
    in_flight: crate::video_output::InFlight,
    ten_bit: bool,
    surface_generation: u64,
    low_latency_request_accepted: bool,
    decoder: Option<IMFTransform>,
    #[cfg(feature = "vendor-video")]
    vendor: Option<evoparseq_video::Decoder>,
    #[cfg(feature = "vendor-video")]
    display: Option<evoparseq_video::display::Session>,
    zero_copy_status: Option<String>,
    fallback: Option<String>,
    _manager: Option<IMFDXGIDeviceManager>,
    renderer: Option<Renderer>,
    output_format: Option<OutputFormat>,
    _runtime: Option<Runtime>,
    // Last field: native objects above are dropped on their owner before the
    // release deadline is completed. No observer owns a decoder/texture.
    _release: NativeRelease,
}
impl Session {
    fn has_vsr(&self) -> bool {
        self.renderer.as_ref().is_some_and(|r| r.vsr.is_some())
    }
    unsafe fn reset_preserving_renderer(
        &mut self,
        codec: crate::video_stream::Codec,
        hevc: Option<crate::video_stream::HevcConfiguration>,
        rotation: u8,
        shared: &Shared,
    ) -> Result<bool> {
        shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin_native_call(NativeOperation::Setup, Instant::now());
        let result = (|| {
            if self.renderer.is_none()
                || (codec == crate::video_stream::Codec::Hevc) != self.hevc.is_some()
                || hevc.is_some_and(|h| (h.bit_depth == 10) != self.ten_bit)
            {
                return Ok(false);
            }
            // Retire cached decoder views before replacing its reference pool. RGB
            // effect textures and the SDK instance stay on the original device.
            #[cfg(evoparseq_product)]
            if self.direct.is_some() {
                return Ok(false);
            }
            let renderer = self.renderer.as_mut().unwrap();
            renderer.processor = None;
            renderer.pending_present = false;
            #[cfg(evoparseq_product)]
            {
                renderer.deferred_compute = None;
            }
            renderer.latency_slot = false;
            renderer.rotation = rotation;
            if let Some(decoder) = &self.decoder {
                api(
                    "video-process-input",
                    decoder.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0),
                )?;
                api(
                    "video-process-input",
                    decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0),
                )?;
            } else {
                #[cfg(feature = "vendor-video")]
                if !self.vendor.as_mut().is_some_and(|v| v.reset_direct()) {
                    return Ok(false);
                }
                #[cfg(not(feature = "vendor-video"))]
                return Ok(false);
            }
            self.hevc = hevc;
            self.rotation = rotation;
            self.in_flight = Default::default();
            crate::event_log::record(
                "INFO",
                "video_renderer_preserved",
                serde_json::json!({"vsr":renderer.vsr.is_some()}),
            );
            Ok(true)
        })();
        shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish_native_call(Instant::now());
        result
    }
    fn pending_wait_handle(&self) -> Option<HANDLE> {
        let renderer = self.renderer.as_ref()?;
        #[cfg(evoparseq_product)]
        let compute = matches!(self.hardware, Some(Hardware::Evo(..)));
        #[cfg(not(evoparseq_product))]
        let compute = false;
        if !(renderer.mode.low_latency() || compute)
            || !renderer.pending_present
            || renderer.latency_slot
        {
            return None;
        }
        renderer.latency_event.as_ref().map(|event| event.0)
    }
    fn has_pending_display(&self) -> bool {
        self.renderer.as_ref().is_some_and(|r| r.pending_present)
    }
    unsafe fn retry_display(
        &mut self,
        shared: &Shared,
        window: &crate::window::Window,
        after_cabac: bool,
    ) -> Result<bool> {
        let Some(renderer) = &mut self.renderer else {
            return Ok(false);
        };
        if !renderer.pending_present {
            return Ok(false);
        }
        #[cfg(evoparseq_product)]
        if let Some(start) = renderer.deferred_compute {
            if !renderer.poll_slot(shared) {
                return Ok(false);
            }
            renderer.pending_present = false;
            renderer.deferred_compute = None;
            let converted = (|| {
                let Some(Hardware::Evo(decoder, _)) = &mut self.hardware else {
                    return Err(unavailable("video-evohevc-deferred"));
                };
                let size = renderer.compute_size()?;
                if size.0 == 0 || size.1 == 0 {
                    return Ok(None);
                }
                let back = renderer.compute_target(size)?;
                decoder
                    .display_latest(&back, size)
                    .map_err(|_| unavailable("video-evohevc-output"))?;
                Ok(Some(size))
            })();
            let Some(size) = finish_deferred(shared, &mut renderer.pending_present, converted)?
            else {
                return Ok(true);
            };
            if crate::event_log::enabled()
                && renderer
                    .compute_log
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                renderer.compute_log = Some(Instant::now());
                crate::event_log::record(
                    "INFO",
                    "evohevc_deferred_display",
                    serde_json::json!({"defer_to_submit_us":start.elapsed().as_micros(),"relay_refreshes":evoparseq_core::diagnostics::active_relay_refreshes(),"output_width":size.0,"output_height":size.1,"fullscreen":window.is_fullscreen()}),
                );
            }
        }
        renderer.retry_output(shared, window, self.surface_generation, after_cabac)
    }
    fn renderer_name(&self) -> &'static str {
        #[cfg(feature = "vendor-video")]
        if self.display.is_some() {
            return if self.ten_bit {
                "Original P010 / Windows Presentation API"
            } else {
                "Original NV12 / Windows Presentation API"
            };
        }
        #[cfg(evoparseq_product)]
        if matches!(self.hardware, Some(Hardware::Evo(..))) {
            return "EvoHEVC compute / DXGI";
        }
        "D3D11 VideoProcessor / DXGI"
    }
    fn adapter_name(&self) -> String {
        #[cfg(feature = "vendor-video")]
        if let Some(display) = &self.display {
            return display.adapter().into();
        }
        self.renderer.as_ref().unwrap().adapter.clone()
    }
    unsafe fn create(
        hwnd: HWND,
        (verify_synthetic_pixels, _window): (bool, &crate::window::Window),
        preferred_gpu: Option<&crate::connection_settings::GpuPreference>,
        (codec, _startup, prepared): (crate::video_stream::Codec, &[u8], Option<PreparedAv1>),
        hevc: Option<crate::video_stream::HevcConfiguration>,
        surface_generation: u64,
        policy: (bool, bool, PresentationMode),
    ) -> Result<Self> {
        let (_allow_vendor, _zero_copy, presentation_mode) = policy;
        let prepared =
            prepared.filter(|_| codec == crate::video_stream::Codec::Av1 && _allow_vendor);
        let mut fallback = None;
        let zero_copy_status =
            _zero_copy.then(|| "Unavailable: select a supported GPU and enable HEVC".into());
        #[cfg(feature = "vendor-video")]
        let mut zero_copy_status = zero_copy_status;
        #[cfg(feature = "vendor-video")]
        if _allow_vendor
            && codec == crate::video_stream::Codec::Hevc
            && hevc.is_some_and(|h| matches!(h.bit_depth, 8 | 10))
        {
            let candidate = (|| -> anyhow::Result<Option<Self>> {
                let config = hevc.ok_or_else(|| anyhow::anyhow!("missing HEVC parameters"))?;
                anyhow::ensure!(
                    matches!(
                        (config.profile, config.chroma, config.bit_depth),
                        (1, 1, 8) | (2, 1, 10) | (4, 3, 8 | 10)
                    ),
                    "unsupported vendor color format"
                );
                let (probe, probe_context) =
                    create_device(preferred_gpu).map_err(|e| anyhow::anyhow!("{}", e.stage))?;
                let dxgi: IDXGIDevice = probe.cast()?;
                let adapter = dxgi.GetAdapter()?.GetDesc()?;
                let mode = evoparseq_video::normal_mode(
                    adapter.VendorId,
                    config.chroma,
                    config.bit_depth,
                )?;
                if _zero_copy && config.chroma == 3 {
                    zero_copy_status = Some("This format uses normal GPU rendering".into());
                }
                let luid = (u64::from(adapter.AdapterLuid.HighPart as u32) << 32)
                    | u64::from(adapter.AdapterLuid.LowPart);
                drop((probe_context, probe));
                if _zero_copy
                    && config.chroma == 1
                    && matches!(config.bit_depth, 8 | 10)
                    && evoparseq_video::original_surface_vendor_allowed(adapter.VendorId)
                {
                    match evoparseq_video::display::Session::open(
                        luid,
                        hwnd,
                        config.bit_depth == 10,
                    ) {
                        Ok(display) => {
                            return Ok(Some(Self {
                                hevc,
                                rotation: 0,
                                in_flight: Default::default(),
                                ten_bit: config.bit_depth == 10,
                                surface_generation,
                                low_latency_request_accepted: false,
                                decoder: None,
                                vendor: None,
                                display: Some(display),
                                zero_copy_status: Some(
                                    if config.bit_depth == 10 {
                                        "Starting original P010 surface presentation"
                                    } else {
                                        "Starting original NV12 surface presentation"
                                    }
                                    .into(),
                                ),
                                fallback: None,
                                _manager: None,
                                renderer: None,
                                output_format: None,
                                _runtime: None,
                                _release: NativeRelease::default(),
                            }))
                        }
                        Err(error) => {
                            anyhow::bail!("original-surface presentation unavailable: {error:#}");
                        }
                    }
                }
                let vendor = evoparseq_video::Decoder::open(
                    mode,
                    luid,
                    (config.width, config.height),
                    (config.visible_width, config.visible_height),
                    u8::try_from(config.bit_depth)?,
                )?;
                let device = vendor.native_device()?;
                let context = device.GetImmediateContext()?;
                let renderer = Renderer::create_on_device(
                    hwnd,
                    device,
                    context,
                    presentation_mode,
                    false,
                    false,
                )
                .map_err(|e| anyhow::anyhow!("{}", e.stage))?;
                Ok(Some(Self {
                    hevc,
                    rotation: 0,
                    in_flight: Default::default(),
                    ten_bit: config.bit_depth == 10,
                    surface_generation,
                    low_latency_request_accepted: vendor.low_latency_request_accepted(),
                    decoder: None,
                    vendor: Some(vendor),
                    display: None,
                    zero_copy_status: zero_copy_status.clone(),
                    fallback: None,
                    _manager: None,
                    renderer: Some(renderer),
                    output_format: None,
                    _runtime: None,
                    _release: NativeRelease::default(),
                }))
            })();
            match candidate {
                Ok(Some(session)) => return Ok(session),
                Ok(None) => {}
                Err(error) => {
                    if _zero_copy {
                        zero_copy_status = Some(format!("Fallback: {error:#}"));
                    }
                    fallback = Some(format!("Using Media Foundation: {error:#}"));
                }
            }
        }
        if !_allow_vendor && !verify_synthetic_pixels {
            fallback = Some("Using Media Foundation after vendor decoder recovery".into());
        }
        if fallback.is_some() {
            crate::event_log::record(
                "WARN",
                "video_mf_fallback_attempted",
                serde_json::json!({"fallback":true,"bit_depth":hevc.map(|h|h.bit_depth),
                    "chroma":hevc.map(|h|h.chroma),"surface_generation":surface_generation}),
            );
        }
        let (runtime, warm) = match prepared {
            Some(p) => (p.runtime, Some(p.device)),
            None => (Runtime::start()?, None),
        };
        #[cfg(evoparseq_product)]
        let request = _window
            .panel
            .video
            .lock()
            .unwrap()
            .map(|live| live.video)
            .ok_or_else(|| unavailable("video-request-missing"))?;
        #[cfg(evoparseq_product)]
        if hevc.is_some_and(|h| !request.matches_samples(h.bit_depth, h.chroma)) {
            return Err(unavailable("video-hevc-request-mismatch"));
        }
        #[cfg(evoparseq_product)]
        let compute = request.evohevc;
        #[cfg(not(evoparseq_product))]
        let compute = false;
        #[cfg(evoparseq_product)]
        let automatic = if compute && preferred_gpu.is_none() {
            use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut adapters = api("video-gpu-enumeration", crate::gpu_windows::enumerate())?;
            let mut enumeration_error = false;
            let candidates = adapters.iter().map(|a| {
                let vendor = a.preference.vendor_id;
                if crate::desktop::compute_decoder(vendor).is_some() {
                    for i in 0..64 {
                        let output = match a.handle.EnumOutputs(i) {
                            Ok(output) => output,
                            Err(e) => {
                                enumeration_error |= e.code() != DXGI_ERROR_NOT_FOUND;
                                break;
                            }
                        };
                        match output.GetDesc() {
                            Ok(d) if d.AttachedToDesktop.as_bool() && d.Monitor == monitor => {
                                return (vendor, true)
                            }
                            Ok(_) => {}
                            Err(_) => enumeration_error = true,
                        }
                    }
                }
                (vendor, false)
            });
            let (index, matched) = crate::desktop::compute_adapter_index(candidates)
                .ok_or_else(|| unavailable("video-evohevc-adapter"))?;
            if !matched {
                crate::event_log::record(
                    "WARN",
                    "evohevc_monitor_fallback",
                    serde_json::json!({
                        "output_query_error":enumeration_error,
                        "vendor":adapters[index].preference.vendor_id,
                    }),
                );
            }
            Some(adapters.swap_remove(index).preference)
        } else {
            None
        };
        #[cfg(evoparseq_product)]
        let preferred_gpu = preferred_gpu.or(automatic.as_ref());
        let (device, context, _intel) = match warm.filter(|_| !compute) {
            Some(warm) => (warm.device, warm.context, warm.intel),
            None => {
                let (device, context) = create_device(preferred_gpu)?;
                (device, context, None)
            }
        };
        let mut renderer = Renderer::create_on_device(
            hwnd,
            device,
            context,
            presentation_mode,
            compute,
            cfg!(evoparseq_product)
                && !_zero_copy
                && !compute
                && !verify_synthetic_pixels
                && _window.ai_upscale_quality() != 0,
        )?;
        renderer.verify_synthetic_pixels = verify_synthetic_pixels;
        #[cfg(evoparseq_product)]
        {
            renderer.hdr = request.hdr;
            renderer.av1_1080 = codec == crate::video_stream::Codec::Av1
                && (request.width, request.height) == (1920, 1080);
            let device = &renderer.device;
            let dxgi: IDXGIDevice = api("video-device", device.cast())?;
            let adapter = api("video-adapter", dxgi.GetAdapter())?;
            let vendor = api("video-vendor", adapter.GetDesc())?.VendorId;
            let (width, height) = hevc.map_or((request.width, request.height), |h| {
                (h.visible_width, h.visible_height)
            });
            let hardware = if compute {
                let label = crate::desktop::compute_decoder(vendor)
                    .ok_or_else(|| unavailable("video-evohevc-adapter"))?;
                if codec != crate::video_stream::Codec::Hevc
                    || !hevc.is_some_and(|h| h.bit_depth == 8 && h.chroma == 1 && h.profile == 1)
                {
                    return Err(unavailable("video-evohevc-format"));
                }
                let mut decoder =
                    crate::hevc_compute::Decoder::new(device, &renderer.cleanup.0, width, height)
                        .map_err(|_| unavailable("video-evohevc-init"))?;
                decoder.enable_timing();
                Some(Hardware::Evo(Box::new(decoder), label))
            } else {
                open_native(
                    vendor,
                    _allow_vendor,
                    || {
                        crate::amf_decode::Decoder::open(
                            device,
                            codec,
                            width,
                            height,
                            request.is_10bit(),
                        )
                        .map(Hardware::Amd)
                    },
                    || {
                        let mut decoder = match _intel {
                            Some(warm) => warm,
                            None => Box::new(crate::vpl_decode::Decoder::open(device, codec)?),
                        };
                        if _zero_copy {
                            // Fail before consuming the startup picture. The MF transform
                            // below can use the same device and compressed input immediately.
                            decoder.prepare_direct(device, _startup)?;
                        }
                        Ok(Hardware::Intel(decoder))
                    },
                )
                .unwrap_or_else(|_| {
                    fallback = Some("Native decoder initialization failed".into());
                    crate::event_log::record(
                        "WARN",
                        "video_mf_fallback_attempted",
                        serde_json::json!({"stage":"native_init"}),
                    );
                    None
                })
            };
            if hardware.is_some() {
                let mut direct = direct_output(
                    _zero_copy,
                    compute,
                    request.full_chroma,
                    verify_synthetic_pixels,
                    || crate::direct_output::Presenter::new(&renderer.device, hwnd),
                    || Ok(()),
                )?;
                if let (Some(presenter), Some(Hardware::Intel(decoder))) = (&mut direct, &hardware)
                {
                    presenter
                        .register_target(
                            decoder
                                .direct_target()
                                .ok_or_else(|| unavailable("video-zero-copy-unavailable"))?,
                        )
                        .map_err(|_| unavailable("video-zero-copy-unavailable"))?;
                }
                let zero_copy_status = direct
                    .as_ref()
                    .map(|_| "Starting".to_string())
                    .or(zero_copy_status);
                return Ok(Self {
                    direct,
                    hardware,
                    hevc,
                    rotation: 0,
                    in_flight: Default::default(),
                    ten_bit: request.is_10bit(),
                    surface_generation,
                    low_latency_request_accepted: true,
                    decoder: None,
                    zero_copy_status,
                    fallback: None,
                    _manager: None,
                    renderer: Some(renderer),
                    output_format: None,
                    _runtime: Some(runtime),
                    _release: NativeRelease::default(),
                });
            }
        }
        let mut token = 0;
        let mut manager = None;
        api(
            "video-dxgi-manager",
            MFCreateDXGIDeviceManager(&mut token, &mut manager),
        )?;
        let manager = manager.ok_or_else(|| unavailable("video-dxgi-manager-null"))?;
        api(
            "video-dxgi-reset",
            manager.ResetDevice(&renderer.device, token),
        )?;
        #[cfg(evoparseq_product)]
        let ten_bit = request.is_10bit();
        #[cfg(not(evoparseq_product))]
        let ten_bit = renderer.hdr || hevc.is_some_and(|h| h.bit_depth == 10);
        let decoder = create_decoder(codec, ten_bit, hevc.is_some_and(|h| h.chroma == 3))?;
        let attrs = api("video-decoder-attributes", decoder.GetAttributes())?;
        if api(
            "video-decoder-d3d11-aware",
            attrs.GetUINT32(&MF_SA_D3D11_AWARE),
        )? == 0
        {
            return Err(unavailable("video-decoder-not-d3d11-aware"));
        }
        // The documented Microsoft H.264 decoder property uses VT_UI4 (unlike
        // other codecs' VT_BOOL). Request through ICodecAPI; rejection is optional.
        let low_latency_request_accepted = decoder.cast::<ICodecAPI>().is_ok_and(|codec_api| {
            let value = VARIANT {
                Anonymous: VARIANT_0 {
                    Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                        vt: if codec == crate::video_stream::Codec::H264 {
                            VT_UI4
                        } else {
                            VT_BOOL
                        },
                        Anonymous: if codec == crate::video_stream::Codec::H264 {
                            VARIANT_0_0_0 { ulVal: 1 }
                        } else {
                            VARIANT_0_0_0 {
                                boolVal: windows::Win32::Foundation::VARIANT_TRUE,
                            }
                        },
                        ..Default::default()
                    }),
                },
            };
            codec_api
                .SetValue(&CODECAPI_AVLowLatencyMode, &value)
                .is_ok()
        });
        // Documented MFT alternative for HEVC decoders that do not accept
        // ICodecAPI. MF_LOW_LATENCY stores BOOL as UINT32. Preserve the
        // existing H.264 setup; acceptance is not a latency measurement.
        let low_latency_request_accepted = low_latency_request_accepted
            || (codec != crate::video_stream::Codec::H264
                && attrs.SetUINT32(&MF_LOW_LATENCY, 1).is_ok());
        api(
            "video-decoder-set-manager",
            decoder.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize),
        )?;
        #[cfg(evoparseq_product)]
        let direct = direct_output(
            _zero_copy,
            compute,
            request.full_chroma,
            verify_synthetic_pixels,
            || crate::direct_output::Presenter::new(&renderer.device, hwnd),
            // The decoder reads this from its transform attributes before BEGIN_STREAMING.
            || request_displayable(Ok(attrs.clone())),
        )?;
        #[cfg(evoparseq_product)]
        let zero_copy_status = direct.as_ref().map(|_| String::from("Starting"));
        let input = api("video-input-type-create", MFCreateMediaType())?;
        api(
            "video-input-major",
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video),
        )?;
        api(
            "video-input-codec",
            input.SetGUID(
                &MF_MT_SUBTYPE,
                &match codec {
                    crate::video_stream::Codec::H264 => MFVideoFormat_H264,
                    crate::video_stream::Codec::Hevc => MFVideoFormat_HEVC_ES,
                    crate::video_stream::Codec::Av1 => MFVideoFormat_AV1,
                },
            ),
        )?;
        #[cfg(evoparseq_product)]
        if codec == crate::video_stream::Codec::Av1 {
            let video = request;
            let coded = evoparseq_core::h264::av1_sequence_size(_startup);
            let (width, height) = coded.unwrap_or((video.width, video.height));
            api(
                "video-input-av1-format",
                set_av1_geometry(&input, width, height, video.fps),
            )?;
            crate::event_log::record(
                "INFO",
                "video_mf_av1_input",
                serde_json::json!({"width":width,"height":height,"fps":video.fps,"sequence_size":coded.is_some(),"ten_bit":ten_bit}),
            );
        }
        if codec == crate::video_stream::Codec::Hevc {
            let config = hevc.ok_or_else(|| unavailable("video-hevc-sps-missing"))?;
            if !matches!(
                (config.chroma, config.profile, config.bit_depth),
                (1, 1 | 2, 8) | (1, 2, 10) | (3, 4, 8)
            ) {
                crate::event_log::record(
                    "ERROR",
                    "video_mf_fallback_unavailable",
                    serde_json::json!({"reason":"Media Foundation requires HEVC Main/Main10 4:2:0",
                        "bit_depth":config.bit_depth,"chroma":config.chroma}),
                );
                return Err(unavailable("video-hevc-requires-main-or-main10-420"));
            }
            api(
                "video-input-hevc-main",
                input.SetUINT32(&MF_MT_MPEG2_PROFILE, config.profile),
            )?;
            // Unlike the H.264 transform, HEVC may enumerate a placeholder NV12
            // type yet reject SetOutputType without known input geometry.
            api(
                "video-input-hevc-size",
                input.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(config.width) << 32) | u64::from(config.height),
                ),
            )?;
        }
        api("video-input-type", decoder.SetInputType(0, &input, 0))?;
        let mut result = Self {
            hevc,
            rotation: 0,
            in_flight: Default::default(),
            ten_bit,
            surface_generation,
            low_latency_request_accepted,
            #[cfg(evoparseq_product)]
            hardware: None,
            #[cfg(evoparseq_product)]
            direct,
            decoder: Some(decoder),
            #[cfg(feature = "vendor-video")]
            vendor: None,
            #[cfg(feature = "vendor-video")]
            display: None,
            zero_copy_status,
            fallback,
            _manager: Some(manager),
            renderer: Some(renderer),
            output_format: None,
            _runtime: Some(runtime),
            _release: NativeRelease::default(),
        };
        result.output_type()?;
        api(
            "video-begin-streaming",
            result
                .mf()?
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0),
        )?;
        api(
            "video-start-stream",
            result
                .mf()?
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0),
        )?;
        Ok(result)
    }
    fn mf(&self) -> Result<&IMFTransform> {
        self.decoder
            .as_ref()
            .ok_or_else(|| unavailable("video-mf-unavailable"))
    }
    fn name(&self, codec: crate::video_stream::Codec) -> &'static str {
        #[cfg(evoparseq_product)]
        if let Some(h) = &self.hardware {
            return match h {
                Hardware::Evo(_, label) => label,
                Hardware::Amd(_) => "AMD AMF",
                Hardware::Intel(_) => "Intel oneVPL",
            };
        }
        #[cfg(feature = "vendor-video")]
        if self.display.is_some() {
            return "Direct D3D11 HEVC";
        }

        #[cfg(feature = "vendor-video")]
        if let Some(vendor) = &self.vendor {
            return vendor.name();
        }
        match codec {
            crate::video_stream::Codec::H264 => "Media Foundation H.264",
            crate::video_stream::Codec::Hevc => "Media Foundation HEVC",
            crate::video_stream::Codec::Av1 => "Media Foundation AV1",
        }
    }
    unsafe fn output_type(&mut self) -> Result<()> {
        let full = self.hevc.is_some_and(|h| h.chroma == 3);
        let mut rejected = None;
        for index in 0..32 {
            let media = match self.mf()?.GetOutputAvailableType(0, index) {
                Err(e) if e.code() == MF_E_NO_MORE_TYPES => break,
                other => api("video-output-enumerate", other)?,
            };
            if api("video-output-subtype", media.GetGUID(&MF_MT_SUBTYPE))?
                == if full && self.ten_bit {
                    MFVideoFormat_Y410
                } else if full {
                    MFVideoFormat_AYUV
                } else if self.ten_bit {
                    MFVideoFormat_P010
                } else {
                    MFVideoFormat_NV12
                }
            {
                let selected = self.mf()?.SetOutputType(0, &media, 0);
                if let Err(e) = &selected {
                    if e.code() == MF_E_INVALIDMEDIATYPE {
                        rejected = Some(e.clone());
                        continue;
                    }
                }
                api(
                    if full {
                        "video-output-set-ayuv"
                    } else if self.ten_bit {
                        "video-output-set-p010"
                    } else {
                        "video-output-set-nv12"
                    },
                    selected,
                )?;
                // Geometry can remain unspecified until the first decoded sample.
                self.output_format = None;
                // A stream change may replace the decoder's texture pool.
                self.renderer.as_mut().unwrap().processor = None;
                let stream = api(
                    "video-output-stream-info",
                    self.mf()?.GetOutputStreamInfo(0),
                )?;
                if stream.dwFlags
                    & ((MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32)
                    == 0
                {
                    return Err(unavailable("video-output-requires-cpu-buffer"));
                }
                return Ok(());
            }
        }
        if let Some(error) = rejected {
            return api(
                if full {
                    "video-output-set-ayuv"
                } else if self.ten_bit {
                    "video-output-set-p010"
                } else {
                    "video-output-set-nv12"
                },
                Err(error),
            );
        }
        Err(unavailable(if full {
            "video-output-ayuv-unavailable"
        } else if self.ten_bit {
            "video-output-p010-unavailable"
        } else {
            "video-output-nv12-unavailable"
        }))
    }
    unsafe fn feed(
        &mut self,
        frame: &Frame,
        shared: &Shared,
        window: &crate::window::Window,
    ) -> Result<()> {
        #[cfg(evoparseq_product)]
        let prepared = if let Some(Hardware::Evo(decoder, _)) = &mut self.hardware {
            if !frame.picture {
                return Ok(());
            }
            let picture = decoder
                .prepare_picture(&frame.bytes, frame.idr)
                .map_err(|_| unavailable("video-evohevc-input"))?;
            // A slot can open during CABAC. Consume it before changing GPU metadata,
            // only while the successor still has time and no catch-up is needed.
            if self.has_pending_display() && retry_after_work(shared, frame) {
                self.retry_display(shared, window, true)?;
            }
            Some(picture)
        } else {
            None
        };
        #[cfg(evoparseq_product)]
        if let Some(vendor) = &mut self.hardware {
            if !frame.picture {
                return Ok(());
            }
            let renderer = self.renderer.as_mut().unwrap();
            let start = Instant::now();
            let generation = self.surface_generation;
            if let Hardware::Evo(decoder, _) = vendor {
                let h = self
                    .hevc
                    .ok_or_else(|| unavailable("video-evohevc-format"))?;
                let presented = renderer.compute_frame(
                    decoder,
                    prepared.ok_or_else(|| unavailable("video-evohevc-input"))?,
                    shared,
                    window.is_fullscreen(),
                )?;
                update(shared, |s| {
                    s.record_decoder_input(frame.bytes.len());
                    s.frames_decoded += 1;
                    s.gpu_surface_output = true;
                    s.d3d11_decoder_surface = Some(false);
                    s.width = Some(h.visible_width);
                    s.height = Some(h.visible_height);
                    s.nominal_range = Some(2);
                    s.decoded_bit_depth = Some(8);
                    s.decoded_chroma = Some("4:2:0");
                    match presented {
                        Presentation::Presented => s.frames_presented += 1,
                        Presentation::Busy => s.presentations_busy += 1,
                        Presentation::NotVisible => s.presentations_not_visible += 1,
                    }
                });
                if presented == Presentation::Presented {
                    window.set_video_ready_for(generation, true);
                }
                return Ok(());
            }
            let mut presentation_error = None;
            let consume = |texture: &ID3D11Texture2D,
                           width: u32,
                           height: u32,
                           lease: crate::direct_output::Lease|
             -> anyhow::Result<()> {
                let ready = Instant::now();
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                let source = vendor_rect(
                    &desc,
                    texture.GetDevice()?.as_raw() == renderer.device.as_raw(),
                    (width, height),
                    self.hevc.is_some_and(|h| h.chroma == 3),
                    self.ten_bit,
                    renderer.av1_1080,
                )?;
                let height = source.bottom as u32;
                let color = crate::video_color::processor_color(Some(1), Some(2));
                if let Some(direct) = self.direct.as_mut() {
                    let size = renderer.compute_size().map_err(|e| {
                        presentation_error = Some(e);
                        anyhow::anyhow!("viewport unavailable")
                    })?;
                    let shown = crate::direct_output::submit_surface(
                        &desc,
                        0,
                        renderer.hdr,
                        None,
                        Some(2),
                        size,
                        |space| direct.submit(lease, texture, source, size, space),
                    )
                    .inspect_err(|_| {
                        presentation_error = Some(unavailable("video-zero-copy-process"));
                    })?;
                    update(shared, |s| {
                        crate::direct_output::record_decode(
                            s,
                            (width, height),
                            self.ten_bit,
                            ready.duration_since(start),
                        );
                        crate::direct_output::record_present(s, shown, self.ten_bit);
                    });
                    if shown {
                        window.set_video_ready_for(generation, true);
                    }
                    return Ok(());
                }
                // AMF/oneVPL may have freed a DXGI slot during decode.
                // Retry the existing RGB backbuffer only with playout slack.
                if renderer.pending_present && retry_after_work(shared, frame) {
                    renderer
                        .retry_output(shared, window, generation, false)
                        .map_err(|e| {
                            presentation_error = Some(e);
                            anyhow::anyhow!("presentation retry failed")
                        })?;
                }
                let presented = renderer
                    .present_ready(texture, 0, source, color, shared, window, ready)
                    .map_err(|e| {
                        presentation_error = Some(e);
                        anyhow::anyhow!("presentation failed")
                    })?;
                update(shared, |s| {
                    record_vendor(
                        s,
                        &desc,
                        (width, height),
                        self.ten_bit,
                        ready.duration_since(start),
                        &presented,
                    )
                });
                if presented == Presentation::Presented {
                    window.set_video_ready_for(generation, true);
                }
                Ok(())
            };
            match vendor {
                Hardware::Evo(..) => unreachable!("compute presents directly"),
                Hardware::Amd(d) => d.decode(&frame.bytes, consume),
                Hardware::Intel(d) => d.decode(&frame.bytes, consume),
            }
            .map_err(|error| {
                if let Some(damage) = error.downcast_ref::<crate::vpl_decode::DamagedAv1>() {
                    crate::event_log::record(
                        "WARN",
                        "av1_decoder_corruption",
                        serde_json::json!({"flags":damage.0,"key":frame.idr}),
                    );
                    return unavailable(if damage.major() {
                        "video-av1-major"
                    } else {
                        "video-av1-damaged"
                    });
                }
                presentation_error.unwrap_or_else(|| {
                    update(shared, |s| {
                        s.decoder_fallback = Some("Native decoder processing failed".into())
                    });
                    unavailable("video-vendor-process")
                })
            })?;
            update(shared, |s| {
                s.record_decoder_input(frame.bytes.len());
                let timings = match vendor {
                    Hardware::Intel(d) => d.timings.take(),
                    Hardware::Amd(_) | Hardware::Evo(..) => None,
                };
                if let Some((submit, sync)) = timings {
                    s.local_timing.vpl_submit.record(submit);
                    s.local_timing.vpl_sync.record(sync);
                }
            });
            return Ok(());
        }
        self.in_flight.begin(frame.timestamp_100ns);
        #[cfg(feature = "vendor-video")]
        if let Some(display) = &mut self.display {
            let catching_up = {
                let q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                q.should_skip_display()
            };
            let hwnd = window
                .ensure_video_surface()
                .map_err(|_| unavailable("video-surface-create"))?;
            let mut rect = windows_sys::Win32::Foundation::RECT::default();
            if windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd as _, &mut rect) == 0
            {
                return Err(unavailable("video-surface-size"));
            }
            let size = (
                (rect.right - rect.left).max(1) as u32,
                (rect.bottom - rect.top).max(1) as u32,
            );
            let result = display.feed(
                &frame.bytes,
                window.direct_presentation_allowed() && !catching_up,
                size,
                |layout| {
                    crate::viewport::Viewport {
                        source: (layout.width, layout.height),
                        client: size,
                    }
                    .rect()
                    .ok_or_else(|| anyhow::anyhow!("invalid viewport"))
                },
                |sequence, ready, dispatch, prepare, present| {
                    update(shared, |s| {
                        if let Some(age) = self.in_flight.ready(Some(sequence), None, ready) {
                            s.local_timing.decoder_residence.record(age);
                        }
                        s.local_timing.surface_dispatch.record(dispatch);
                        s.local_timing.presentation_prepare.record(prepare);
                        s.local_timing.present_call.record(present);
                        s.local_timing.output_service_ns = s
                            .local_timing
                            .output_service_ns
                            .saturating_add(ready.elapsed().as_nanos());
                    })
                },
            );
            let output = result.map_err(|error| {
                update(shared, |s| {
                    s.zero_copy_status =
                        Some(format!("Fallback: {error}; using the normal GPU renderer"))
                });
                unavailable("video-zero-copy-process")
            })?;
            update(shared, |s| {
                s.record_decoder_input(frame.bytes.len());
                s.frames_decoded += output.decoded as u64;
                if catching_up {
                    s.display_updates_skipped += output.decoded as u64;
                }
                s.frames_presented += output.presented as u64;
                s.presentations_busy += output.busy as u64;
                if let Some(layout) = output.layout {
                    s.width = Some(layout.width);
                    s.height = Some(layout.height);
                    s.nominal_range = Some(if layout.full_range { 1 } else { 2 });
                    s.decoded_bit_depth = Some(if self.ten_bit { 10 } else { 8 });
                    s.decoded_chroma = Some("4:2:0");
                    s.gpu_surface_output = true;
                    s.d3d11_decoder_surface = Some(true);
                }
                if output.presented > 0 {
                    s.zero_copy_status =
                        Some(crate::video_output::original_surface_status(self.ten_bit).into());
                }
            });
            if output.presented > 0 {
                window.set_video_ready_for(self.surface_generation, true);
            }
            return Ok(());
        }
        #[cfg(feature = "vendor-video")]
        if let Some(vendor) = &mut self.vendor {
            let renderer = self.renderer.as_mut().unwrap();
            let generation = self.surface_generation;
            let mut consumed = 0usize;
            return vendor
                .feed(&frame.bytes, |picture| {
                    let ready = Instant::now();
                    if let Some(age) = self.in_flight.ready(Some(picture.sequence), None, ready) {
                        update(shared, |s| s.local_timing.decoder_residence.record(age));
                    }
                    consumed += 1;
                    let layout = picture.layout;
                    let source = RECT {
                        left: layout.left as i32,
                        top: layout.top as i32,
                        right: (layout.left + layout.width) as i32,
                        bottom: (layout.top + layout.height) as i32,
                    };
                    let color = crate::video_color::processor_color(
                        Some(1),
                        Some(if layout.full_range { 1 } else { 2 }),
                    );
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    picture.texture.GetDesc(&mut desc);
                    anyhow::ensure!(
                        matches!(
                            desc.Format,
                            DXGI_FORMAT_NV12
                                | DXGI_FORMAT_P010
                                | DXGI_FORMAT_AYUV
                                | DXGI_FORMAT_Y410
                        ) && desc.CPUAccessFlags == 0,
                        "vendor returned an unsupported GPU texture"
                    );
                    anyhow::ensure!(
                        matches!(desc.Format, DXGI_FORMAT_P010 | DXGI_FORMAT_Y410) == self.ten_bit,
                        "vendor output depth differs from stream"
                    );
                    let owner = picture.texture.GetDevice()?;
                    anyhow::ensure!(
                        owner.as_raw() == renderer.device.as_raw(),
                        "cross-device vendor output refused"
                    );
                    let presented = renderer
                        .present_ready(
                            picture.texture,
                            picture.slice,
                            source,
                            color,
                            shared,
                            window,
                            ready,
                        )
                        .map_err(|e| anyhow::anyhow!("{}", e.stage))?;
                    update(shared, |s| {
                        s.frames_decoded = s.frames_decoded.saturating_add(1);
                        s.gpu_surface_output = true;
                        s.d3d11_decoder_surface =
                            Some(desc.BindFlags & D3D11_BIND_DECODER.0 as u32 != 0);
                        let (w, h) = display_extents(layout.width, layout.height, self.rotation);
                        s.width = Some(w);
                        s.height = Some(h);
                        s.nominal_range = Some(if layout.full_range { 1 } else { 2 });
                        s.decoded_bit_depth = Some(
                            if matches!(desc.Format, DXGI_FORMAT_P010 | DXGI_FORMAT_Y410) {
                                10
                            } else {
                                8
                            },
                        );
                        s.decoded_chroma = Some(
                            if matches!(desc.Format, DXGI_FORMAT_AYUV | DXGI_FORMAT_Y410) {
                                "4:4:4"
                            } else {
                                "4:2:0"
                            },
                        );
                        match presented {
                            Presentation::Presented => {
                                s.frames_presented = s.frames_presented.saturating_add(1)
                            }
                            Presentation::Busy => {
                                s.presentations_busy = s.presentations_busy.saturating_add(1)
                            }
                            Presentation::NotVisible => {
                                s.presentations_not_visible =
                                    s.presentations_not_visible.saturating_add(1)
                            }
                        }
                    });
                    if presented == Presentation::Presented {
                        window.set_video_ready_for(generation, true);
                    }
                    Ok(())
                })
                .map(|decoded| {
                    update(shared, |s| {
                        s.record_decoder_input(frame.bytes.len());
                        // VPL can skip display updates while keeping every
                        // compressed picture decoded and its references intact.
                        let skipped = decoded.saturating_sub(consumed) as u64;
                        s.frames_decoded = s.frames_decoded.saturating_add(skipped);
                        s.presentations_busy = s.presentations_busy.saturating_add(skipped);
                        s.display_updates_skipped =
                            s.display_updates_skipped.saturating_add(skipped);
                    })
                })
                .map_err(|error| {
                    update(shared, |s| {
                        s.decoder_fallback = Some(format!(
                            "Using Media Foundation after vendor decoder error: {error:#}"
                        ));
                    });
                    unavailable("video-vendor-process")
                });
        }
        let buffer = api(
            "video-input-buffer",
            MFCreateMemoryBuffer(frame.bytes.len() as u32),
        )?;
        let mut ptr = std::ptr::null_mut();
        api("video-input-lock", buffer.Lock(&mut ptr, None, None))?;
        if ptr.is_null() {
            let _ = buffer.Unlock();
            return Err(unavailable("video-input-null-buffer"));
        }
        std::ptr::copy_nonoverlapping(frame.bytes.as_ptr(), ptr, frame.bytes.len());
        api("video-input-unlock", buffer.Unlock())?;
        api(
            "video-input-length",
            buffer.SetCurrentLength(frame.bytes.len() as u32),
        )?;
        let sample = api("video-input-sample", MFCreateSample())?;
        api("video-input-add-buffer", sample.AddBuffer(&buffer))?;
        api(
            "video-input-timestamp",
            sample.SetSampleTime(frame.timestamp_100ns),
        )?;
        if frame.idr {
            api(
                "video-input-clean-point",
                sample.SetUINT32(&MFSampleExtension_CleanPoint, 1),
            )?;
        }
        let mut result = self.mf()?.ProcessInput(0, &sample, 0);
        if result
            .as_ref()
            .err()
            .is_some_and(|e| e.code() == MF_E_NOTACCEPTING)
        {
            self.output(shared, window)?;
            result = self.mf()?.ProcessInput(0, &sample, 0);
        }
        api("video-process-input", result)?;
        update(shared, |s| s.record_decoder_input(frame.bytes.len()));
        self.output(shared, window)
    }
    unsafe fn output(&mut self, shared: &Shared, window: &crate::window::Window) -> Result<()> {
        for _ in 0..64 {
            let mut out = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0;
            let result = self
                .mf()?
                .ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
            // These COM fields are caller-owned on both success and failure.
            let sample = ManuallyDrop::take(&mut out.pSample);
            drop(ManuallyDrop::take(&mut out.pEvents));
            match result {
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.output_type()?;
                    continue;
                }
                other => api("video-process-output", other)?,
            }
            let sample = sample.ok_or_else(|| unavailable("video-output-null-sample"))?;
            let ready = Instant::now();
            if let Some(age) = self
                .in_flight
                .ready(None, sample.GetSampleTime().ok(), ready)
            {
                update(shared, |s| s.local_timing.decoder_residence.record(age));
            }
            let buffer = api("video-output-buffer", sample.GetBufferByIndex(0))?;
            let dxgi: IMFDXGIBuffer = api("video-output-not-dxgi", buffer.cast())?;
            let mut raw = std::ptr::null_mut();
            api(
                "video-output-texture",
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw),
            )?;
            if raw.is_null() {
                return Err(unavailable("video-output-null-texture"));
            }
            let texture = ID3D11Texture2D::from_raw(raw);
            // Read metadata only: no mapping, readback or additional frame copy.
            // Microsoft documents BIND_DECODER as decoder-API output usage.
            // It is evidence of the DXVA path, not an execution counter.
            let mut texture_desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut texture_desc);
            let decoder_surface = texture_desc.BindFlags & D3D11_BIND_DECODER.0 as u32 != 0;
            let subresource = api("video-output-subresource", dxgi.GetSubresourceIndex())?;
            if self.output_format.is_none() {
                #[cfg(evoparseq_product)]
                if crate::event_log::enabled() {
                    let vendor = texture
                        .GetDevice()
                        .and_then(|d| d.cast::<IDXGIDevice>())
                        .and_then(|d| d.GetAdapter())
                        .and_then(|a| a.GetDesc())
                        .ok()
                        .map(|a| a.VendorId);
                    crate::event_log::record(
                        "INFO",
                        "video_mf_output",
                        serde_json::json!({
                            "vendor_id":vendor,"d3d11_aware":true,"dxgi_manager":true,
                            "decoder_bind":decoder_surface,"format":texture_desc.Format.0,
                            "shared_displayable":texture_desc.MiscFlags & D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0 as u32 != 0,
                            "array_size":texture_desc.ArraySize,"subresource":subresource,
                            "direct_requested":self.direct.is_some()
                        }),
                    );
                }
                let media = api(
                    "video-output-current-type",
                    self.mf()?.GetOutputCurrentType(0),
                )?;
                let format =
                    OutputFormat::read(&media, self.renderer.as_ref().is_some_and(|r| r.hdr))?;
                #[cfg(evoparseq_product)]
                let format = {
                    let mut source = format.source;
                    let height = av1_visible_height(
                        self.renderer.as_ref().is_some_and(|r| r.av1_1080),
                        (source.right - source.left) as u32,
                        (source.bottom - source.top) as u32,
                    );
                    source.bottom = source.top + height as i32;
                    OutputFormat { source, ..format }
                };
                self.output_format = Some(format);
            }
            let OutputFormat {
                source,
                color,
                matrix,
                nominal,
            } = self
                .output_format
                .ok_or_else(|| unavailable("video-output-format-missing"))?;
            update(shared, |s| {
                s.frames_decoded = s.frames_decoded.saturating_add(1);
                s.gpu_surface_output = true;
                s.d3d11_decoder_surface = Some(decoder_surface);
                s.decoded_chroma = Some(
                    if matches!(texture_desc.Format, DXGI_FORMAT_AYUV | DXGI_FORMAT_Y410) {
                        "4:4:4"
                    } else {
                        "4:2:0"
                    },
                );
                s.decoded_bit_depth = Some(
                    if matches!(texture_desc.Format, DXGI_FORMAT_P010 | DXGI_FORMAT_Y410) {
                        10
                    } else {
                        8
                    },
                );
                let (w, h) = display_extents(
                    (source.right - source.left) as u32,
                    (source.bottom - source.top) as u32,
                    self.rotation,
                );
                s.width = Some(w);
                s.height = Some(h);
                s.color_matrix = matrix;
                s.nominal_range = nominal;
            });
            #[cfg(evoparseq_product)]
            if let Some(presenter) = self.direct.as_mut() {
                let renderer = self.renderer.as_ref().unwrap();
                let size = renderer.compute_size()?;
                let shown = present_media_surface(shared, size, self.ten_bit, || {
                    crate::direct_output::submit_surface(
                        &texture_desc,
                        subresource,
                        renderer.hdr,
                        matrix,
                        nominal,
                        size,
                        |space| {
                            presenter.submit(
                                crate::direct_output::Lease::Media { _sample: sample },
                                &texture,
                                source,
                                size,
                                space,
                            )
                        },
                    )
                })?;
                if shown {
                    window.set_video_ready_for(self.surface_generation, true);
                }
                continue;
            }
            let presented = self.renderer.as_mut().unwrap().present_ready(
                &texture,
                subresource,
                source,
                color,
                shared,
                window,
                ready,
            )?;
            update(shared, |s| {
                s.synthetic_pixel_variation_verified =
                    self.renderer.as_ref().unwrap().synthetic_pixels_verified
            });
            update(shared, |s| match presented {
                Presentation::Presented => {
                    s.frames_presented = s.frames_presented.saturating_add(1)
                }
                Presentation::Busy => s.presentations_busy = s.presentations_busy.saturating_add(1),
                Presentation::NotVisible => {
                    s.presentations_not_visible = s.presentations_not_visible.saturating_add(1)
                }
            });
            if presented == Presentation::Presented {
                window.set_video_ready_for(self.surface_generation, true);
            }
        }
        Err(unavailable("video-output-iteration-limit"))
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if let Some(shared) = &self._release.0 {
            shared
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .begin_native_call(NativeOperation::Release, Instant::now());
        }
        #[cfg(evoparseq_product)]
        drop(self.direct.take());
        unsafe {
            if let Some(decoder) = &self.decoder {
                let _ = decoder.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
    }
}

#[cfg(evoparseq_product)]
fn present_media_surface(
    shared: &Shared,
    size: (u32, u32),
    ten: bool,
    submit: impl FnOnce() -> anyhow::Result<bool>,
) -> Result<bool> {
    if size.0 == 0
        || size.1 == 0
        || shared
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .should_skip_display()
    {
        update(shared, |s| s.display_updates_skipped += 1);
        return Ok(false);
    }

    let shown = submit().map_err(|_| {
        update(shared, |s| {
            s.zero_copy_status = Some("Surface unavailable".into())
        });
        unavailable("video-zero-copy-process")
    })?;
    update(shared, |s| {
        crate::direct_output::record_present(s, shown, ten)
    });

    Ok(shown)
}

#[test]
#[cfg(evoparseq_product)]
fn direct_media_skips_obsolete_frames_and_reports_only_successful_submissions() {
    let shared = Arc::new((Mutex::new(Queue::default()), Condvar::new(), None));
    let full = (1920, 1080);
    for size in [(0, 1080), (1920, 0)] {
        assert!(!present_media_surface(&shared, size, true, || panic!("minimized")).unwrap());
    }
    assert!(!present_media_surface(&shared, full, true, || Ok(false)).unwrap());
    update(&shared, |s| {
        assert_eq!(s.display_updates_skipped, 2);
        assert_eq!(s.presentations_busy, 1);
        assert_eq!(s.frames_presented, 0);
        assert!(s.zero_copy_status.is_none());
    });
    let failure =
        present_media_surface(&shared, full, true, || anyhow::bail!("unsupported surface"))
            .unwrap_err();
    assert_eq!(failure.stage, "video-zero-copy-process");
    update(&shared, |s| {
        assert_eq!(s.zero_copy_status.as_deref(), Some("Surface unavailable"));
        assert_eq!(s.frames_presented, 0);
    });
    for (ten, expected) in [(true, "Active · P010"), (false, "Active · NV12")] {
        assert!(present_media_surface(&shared, full, ten, || Ok(true)).unwrap());
        update(&shared, |s| {
            assert_eq!(s.zero_copy_status.as_deref(), Some(expected))
        });
    }
    update(&shared, |s| assert_eq!(s.frames_presented, 2));
}
#[cfg(evoparseq_product)]
fn vendor_rect(
    desc: &D3D11_TEXTURE2D_DESC,
    same_device: bool,
    (width, height): (u32, u32),
    full: bool,
    ten: bool,
    crop: bool,
) -> anyhow::Result<RECT> {
    anyhow::ensure!(
        same_device
            && desc.CPUAccessFlags == 0
            && desc.ArraySize == 1
            && desc.Format
                == if full && ten {
                    DXGI_FORMAT_Y410
                } else if full {
                    DXGI_FORMAT_AYUV
                } else if ten {
                    DXGI_FORMAT_P010
                } else {
                    DXGI_FORMAT_NV12
                }
            && width > 0
            && height > 0
            && width <= desc.Width
            && height <= desc.Height,
        "invalid decoder surface"
    );
    let height = av1_visible_height(crop, width, height);
    let source = RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: height as i32,
    };

    Ok(source)
}
#[cfg(evoparseq_product)]
fn record_vendor(
    s: &mut Snapshot,
    desc: &D3D11_TEXTURE2D_DESC,
    (width, height): (u32, u32),
    ten: bool,
    elapsed: Duration,
    presented: &Presentation,
) {
    s.local_timing.decoder_residence.record(elapsed);
    s.frames_decoded += 1;
    s.gpu_surface_output = true;
    s.d3d11_decoder_surface = Some(desc.BindFlags & D3D11_BIND_DECODER.0 as u32 != 0);
    s.width = Some(width);
    s.height = Some(height);
    s.nominal_range = Some(2);
    s.decoded_bit_depth = Some(if ten { 10 } else { 8 });
    s.decoded_chroma = Some(
        if matches!(desc.Format, DXGI_FORMAT_AYUV | DXGI_FORMAT_Y410) {
            "4:4:4"
        } else {
            "4:2:0"
        },
    );
    match presented {
        Presentation::Presented => s.frames_presented += 1,
        Presentation::Busy => s.presentations_busy += 1,
        Presentation::NotVisible => s.presentations_not_visible += 1,
    }
}
#[cfg(evoparseq_product)]
#[test]
fn native_surfaces_keep_cropping_format_and_presentation_outcomes() {
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: 1920,
        Height: 1088,
        ArraySize: 1,
        BindFlags: D3D11_BIND_DECODER.0 as u32,
        ..Default::default()
    };
    for (format, full, ten, depth, chroma) in [
        (DXGI_FORMAT_NV12, false, false, 8, "4:2:0"),
        (DXGI_FORMAT_P010, false, true, 10, "4:2:0"),
        (DXGI_FORMAT_AYUV, true, false, 8, "4:4:4"),
        (DXGI_FORMAT_Y410, true, true, 10, "4:4:4"),
    ] {
        desc.Format = format;
        let size = (1920, 1082);
        let crop = vendor_rect(&desc, true, size, full, ten, true).unwrap();
        assert_eq!(
            (crop.left, crop.top, crop.right, crop.bottom),
            (0, 0, 1920, 1080)
        );
        assert_eq!(
            vendor_rect(&desc, true, size, full, ten, false)
                .unwrap()
                .bottom,
            1082
        );
        assert!(vendor_rect(&desc, false, size, full, ten, true).is_err());
        assert!(vendor_rect(&desc, true, size, !full, ten, true).is_err());
        for invalid in [(0, 1080), (1920, 0), (1921, 1080), (1920, 1089)] {
            assert!(vendor_rect(&desc, true, invalid, full, ten, true).is_err());
        }
        let mut report = Snapshot::default();
        for result in [
            Presentation::Busy,
            Presentation::NotVisible,
            Presentation::Presented,
        ] {
            record_vendor(
                &mut report,
                &desc,
                (1920, 1080),
                ten,
                Duration::from_millis(1),
                &result,
            );
        }
        assert_eq!(report.frames_decoded, 3);
        assert_eq!(report.frames_presented, 1);
        assert_eq!(report.presentations_busy, 1);
        assert_eq!(report.presentations_not_visible, 1);
        assert_eq!(report.decoded_chroma, Some(chroma));
        assert_eq!(report.decoded_bit_depth, Some(depth));
        assert_eq!(report.d3d11_decoder_surface, Some(true));
        assert_eq!((report.width, report.height), (Some(1920), Some(1080)));
        assert_eq!(report.local_timing.decoder_residence.count, 3);
    }
    desc.ArraySize = 2;
    assert!(vendor_rect(&desc, true, (1920, 1080), true, false, false).is_err());
    desc.ArraySize = 1;
    desc.CPUAccessFlags = 1;
    assert!(vendor_rect(&desc, true, (1920, 1080), true, false, false).is_err());
}
#[derive(Debug, PartialEq, Eq)]
enum Presentation {
    Presented,
    Busy,
    NotVisible,
}
fn presentation_status(status: windows::core::HRESULT) -> Result<Presentation> {
    if status == DXGI_ERROR_WAS_STILL_DRAWING {
        return Ok(Presentation::Busy);
    }
    api("video-present", status.ok())?;
    Ok(if status == windows::core::HRESULT(0) {
        Presentation::Presented
    } else {
        Presentation::NotVisible
    })
}

fn nvidia_vsr_eligible(nvidia: bool, upscale: bool, format: DXGI_FORMAT) -> bool {
    nvidia && upscale && matches!(format, DXGI_FORMAT_NV12 | DXGI_FORMAT_P010)
}

#[cfg(feature = "vendor-video")]
fn intel_output_region((width, height): (u32, u32)) -> D3D11_BOX {
    D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: width,
        bottom: height,
        back: 1,
    }
}

type ProcessorKey = (u32, u32, u32, u32, DXGI_FORMAT, u32, bool);

struct ProcessorFrame {
    source_size: (u32, u32),
    rect: [i32; 4],
    upscale: bool,
    key: ProcessorKey,
}

impl ProcessorFrame {
    fn new(
        texture: &D3D11_TEXTURE2D_DESC,
        visible: (u32, u32),
        rotation: u8,
        client: (u32, u32),
        color: u32,
        nvidia: bool,
    ) -> Result<Self> {
        let source_size = display_extents(visible.0, visible.1, rotation);
        let rect = crate::viewport::Viewport {
            source: source_size,
            client,
        }
        .rect()
        .ok_or_else(|| unavailable("video-viewport"))?;
        let [left, top, right, bottom] = rect;
        let upscale =
            (right - left) as u32 > source_size.0 && (bottom - top) as u32 > source_size.1;
        let nvidia_vsr = nvidia_vsr_eligible(nvidia, upscale, texture.Format);
        let key = (
            texture.Width,
            texture.Height,
            client.0,
            client.1,
            texture.Format,
            color,
            nvidia_vsr,
        );
        Ok(Self {
            source_size,
            rect,
            upscale,
            key,
        })
    }

    fn inactive_vsr(&self, effect_configured: bool, nvidia: bool) -> Option<&'static str> {
        if effect_configured && !self.upscale {
            Some("Inactive: viewport does not upscale the video")
        } else if nvidia && !self.key.6 {
            Some("Inactive: NVIDIA driver VSR requires NV12 or P010 video")
        } else {
            None
        }
    }
}

enum NvidiaVsrRequest {
    Skipped,
    Accepted,
    Rejected(windows::core::Error),
}

impl NvidiaVsrRequest {
    fn configure(
        eligible: bool,
        mut auto_processing: impl FnMut(bool),
        request: impl FnOnce() -> windows::core::Result<()>,
        device_status: impl FnOnce() -> windows::core::Result<()>,
    ) -> Result<Self> {
        auto_processing(eligible);
        if !eligible {
            return Ok(Self::Skipped);
        }
        match request() {
            Ok(()) => {
                crate::event_log::record(
                    "INFO",
                    "video_vsr_driver_request_accepted",
                    serde_json::json!({"vendor":"NVIDIA","hardware_activation_verified":false}),
                );
                Ok(Self::Accepted)
            }
            Err(error) => {
                api("video-processor-vsr", device_status())?;
                auto_processing(false);
                Ok(Self::Rejected(error))
            }
        }
    }
}

const VSR_RETRY: &str = "video-processor-vsr-retry";

fn vsr_blt_result(
    result: windows::core::Result<()>,
    driver_requested: bool,
    device_status: impl FnOnce() -> windows::core::Result<()>,
) -> Result<()> {
    let stage = if result.is_err() && driver_requested {
        api("video-processor-blt", device_status())?;
        VSR_RETRY
    } else {
        "video-processor-blt"
    };
    api(stage, result)
}

fn retry_rejected_vsr<T>(mut present: impl FnMut(Option<Failure>) -> Result<T>) -> Result<T> {
    match present(None) {
        Err(error) if error.stage == VSR_RETRY => present(Some(error)),
        result => result,
    }
}

struct ProcessorCache {
    output_size: (u32, u32),
    rotation_set: bool,
    enumeration: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    key: ProcessorKey,
    nvidia_vsr_requested: bool,
    inputs: Vec<(ID3D11Texture2D, u32, ID3D11VideoProcessorInputView)>,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
}

// Flush deferred destruction only after the renderer's views/swap chain have
// been released. Required before recreating a flip swap chain on the same HWND.
struct ContextCleanup(ID3D11DeviceContext);
impl Drop for ContextCleanup {
    fn drop(&mut self) {
        unsafe {
            self.0.Flush();
        }
    }
}
// Keep the low-latency two-buffer chain. Only NGX needs preserved
// flip contents and an output that also supports shader and UAV bindings.
fn output_policy(compute: bool, rtx: bool) -> (DXGI_SWAP_EFFECT, DXGI_USAGE) {
    let target = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    if rtx && !compute {
        (
            DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            target | DXGI_USAGE_UNORDERED_ACCESS | DXGI_USAGE_SHADER_INPUT,
        )
    } else if compute {
        (
            DXGI_SWAP_EFFECT_FLIP_DISCARD,
            target | DXGI_USAGE_UNORDERED_ACCESS,
        )
    } else {
        (DXGI_SWAP_EFFECT_FLIP_DISCARD, target)
    }
}

#[test]
fn only_rtx_changes_the_flip_contract() {
    let normal = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    assert_eq!(
        output_policy(false, false),
        (DXGI_SWAP_EFFECT_FLIP_DISCARD, normal)
    );
    for rtx in [false, true] {
        assert_eq!(
            output_policy(true, rtx),
            (
                DXGI_SWAP_EFFECT_FLIP_DISCARD,
                normal | DXGI_USAGE_UNORDERED_ACCESS
            )
        );
    }
    assert_eq!(
        output_policy(false, true),
        (
            DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            normal | DXGI_USAGE_UNORDERED_ACCESS | DXGI_USAGE_SHADER_INPUT
        )
    );
}

/// Retry only optional swap-chain flags, before any decoded frame is used.
fn timing_swapchain<T>(
    mut flags: u32,
    mut create: impl FnMut(u32) -> windows::core::Result<T>,
) -> windows::core::Result<(T, u32)> {
    let can_retry = |result: &windows::core::Result<T>| {
        result.as_ref().err().is_some_and(|error| {
            !matches!(
                error.code(),
                DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET | DXGI_ERROR_DEVICE_HUNG
            )
        })
    };
    let mut result = create(flags);
    if can_retry(&result) && flags & DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32 != 0 {
        flags &= !(DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32);
        result = create(flags);
    }
    if can_retry(&result) && flags != 0 {
        flags = 0;
        result = create(flags);
    }
    result.map(|swap| (swap, flags))
}

/// An unsupported optional Present flag can retry the same backbuffer. Device
/// loss and busy/occluded statuses must keep their existing recovery semantics.
fn timing_present(
    mode: PresentationMode,
    allow_tearing: &mut bool,
    mut present: impl FnMut(u32, DXGI_PRESENT) -> windows::core::HRESULT,
) -> windows::core::HRESULT {
    let tearing = *allow_tearing && mode == PresentationMode::Vrr;
    let flags = DXGI_PRESENT_DO_NOT_WAIT
        | if tearing {
            DXGI_PRESENT_ALLOW_TEARING
        } else {
            DXGI_PRESENT(0)
        };
    let status = present(u32::from(mode == PresentationMode::Vsync), flags);
    if tearing && status == DXGI_ERROR_INVALID_CALL {
        *allow_tearing = false;
        present(0, DXGI_PRESENT_DO_NOT_WAIT)
    } else {
        status
    }
}

#[cfg(evoparseq_product)]
enum ComputeSkip {
    DeferredReplaced,
    PresentReplaced,
    Backlog,
    BusySuccessor,
    ConversionError,
}
#[cfg(evoparseq_product)]
impl crate::video_output::Snapshot {
    fn skip_compute(&mut self, reason: ComputeSkip) {
        self.display_updates_skipped += 1;
        let counts = &mut self.compute_skips;
        match reason {
            ComputeSkip::DeferredReplaced => counts.deferred_replaced += 1,
            ComputeSkip::PresentReplaced => counts.present_replaced += 1,
            ComputeSkip::Backlog => counts.backlog += 1,
            ComputeSkip::BusySuccessor => counts.busy_successor += 1,
            ComputeSkip::ConversionError => counts.conversion_error += 1,
        }
    }
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn compute_skips_charge_exactly_one_reason() {
    use ComputeSkip::*;
    let mut report = crate::video_output::Snapshot::default();
    for reason in [
        DeferredReplaced,
        PresentReplaced,
        Backlog,
        BusySuccessor,
        BusySuccessor,
    ] {
        report.skip_compute(reason);
    }
    assert_eq!(report.display_updates_skipped, 5);
    let s = report.compute_skips;
    assert_eq!(
        (
            s.deferred_replaced,
            s.present_replaced,
            s.backlog,
            s.busy_successor,
            s.conversion_error
        ),
        (1, 1, 1, 2, 0)
    );
}

// Only a successfully written back buffer may be retried by Present.
#[cfg(evoparseq_product)]
fn finish_deferred(
    shared: &Shared,
    pending: &mut bool,
    converted: Result<Option<(u32, u32)>>,
) -> Result<Option<(u32, u32)>> {
    *pending = matches!(converted, Ok(Some(_)));
    match &converted {
        Ok(Some(_)) => {}
        Ok(None) => update(shared, |s| s.presentations_not_visible += 1),
        Err(_) => update(shared, |s| s.skip_compute(ComputeSkip::ConversionError)),
    }
    converted
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn deferred_failures_never_present_stale_output() {
    let shared = Arc::new((
        Mutex::new(Queue::with_display_policy(
            crate::video_output::DisplayCatchUpPolicy::Fixed,
        )),
        Condvar::new(),
        None,
    ));
    let mut pending = true;
    assert!(finish_deferred(&shared, &mut pending, Err(unavailable("test"))).is_err());
    assert!(!pending);
    assert!(finish_deferred(&shared, &mut pending, Ok(None))
        .unwrap()
        .is_none());
    assert!(!pending);
    let size = Some((1280, 720));
    assert_eq!(
        finish_deferred(&shared, &mut pending, Ok(size)).unwrap(),
        size
    );
    assert!(pending);
    let q = shared.0.lock().unwrap();
    assert_eq!(q.report.display_updates_skipped, 1);
    assert_eq!(q.report.compute_skips.conversion_error, 1);
    assert_eq!(q.report.presentations_not_visible, 1);
}
#[cfg(evoparseq_product)]
#[derive(Debug, PartialEq, Eq)]
enum ComputeOutput {
    Draw,
    Defer,
    Skip,
    Hidden,
}
#[cfg(evoparseq_product)]
fn compute_output(visible: bool, backlog: bool, due: bool, ready: bool) -> ComputeOutput {
    if !visible {
        ComputeOutput::Hidden
    } else if backlog || (due && !ready) {
        ComputeOutput::Skip
    } else if ready {
        ComputeOutput::Draw
    } else {
        ComputeOutput::Defer
    }
}
#[cfg(all(test, evoparseq_product))]
#[test]
fn compute_never_waits_for_a_busy_target_or_loses_the_last_picture() {
    use ComputeOutput::*;
    assert_eq!(compute_output(false, false, false, true), Hidden);
    assert_eq!(compute_output(true, true, false, true), Skip);
    assert_eq!(compute_output(true, false, true, false), Skip);
    assert_eq!(compute_output(true, false, true, true), Draw);
    assert_eq!(compute_output(true, false, false, true), Draw);
    assert_eq!(compute_output(true, false, false, false), Defer);
}
struct Renderer {
    #[cfg(evoparseq_product)]
    rtx_quality: u8,
    vsr: Option<crate::video_upscale::Effect>,
    vsr_status: Option<&'static str>,
    rotation: u8,
    rotation_context: Option<ID3D11VideoContext1>,
    timing_status: &'static str,
    mode: PresentationMode,
    allow_tearing: bool,
    swap_flags: DXGI_SWAP_CHAIN_FLAG,
    latency_event: Option<LatencyEvent>,
    latency_slot: bool,
    pending_present: bool,
    #[cfg(evoparseq_product)]
    deferred_compute: Option<Instant>,
    #[cfg(evoparseq_product)]
    compute_log: Option<Instant>,
    last_present: Option<Instant>,
    device: ID3D11Device,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    swap: IDXGISwapChain1,
    hwnd: HWND,
    adapter: String,
    verify_synthetic_pixels: bool,
    synthetic_pixels_verified: bool,
    #[cfg(test)]
    rgb10_ramp_levels: Option<usize>,
    size: (u32, u32),
    output_format: DXGI_FORMAT,
    hdr: bool,
    #[cfg(evoparseq_product)]
    av1_1080: bool,
    ten_bit_attempted: bool,
    ten_bit_fallback: Option<String>,
    processor: Option<ProcessorCache>,

    // Fields drop in declaration order; keep the final flush after all views.
    cleanup: ContextCleanup,
}

struct LatencyEvent(HANDLE);
impl Drop for LatencyEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn rgb10_input_color(color: u32) -> DXGI_COLOR_SPACE_TYPE {
    match (color & 4 != 0, (color >> 4) & 3 == 2) {
        (true, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
        (true, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        (false, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
        (false, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
    }
}

fn processor_output_rejected(error: &Failure) -> bool {
    matches!(
        error.stage,
        "video-swapchain-resize"
            | "video-output-colorspace"
            | "video-processor-output-view"
            | "video-processor-null-output"
            | "video-processor-blt"
    ) && !matches!(
        error.hresult.as_deref(),
        Some("0x887A0005" | "0x887A0006" | "0x887A0007")
    )
}

// UHD 770 (0xA780) returned S_OK/false for Y410 -> RGB10 despite correct
// synthetic full/limited BT.709 output (1024/877 gray levels, per-pixel chroma).
// Keep this exception limited to the measured adapter and color spaces. Do not
// extend it to failed API calls, other input formats or unvalidated hardware.
fn measured_y410_query_exception(vendor: u32, device: u32, input: DXGI_FORMAT, color: u32) -> bool {
    vendor == 0x8086
        && device == 0xA780
        && input == DXGI_FORMAT_Y410
        && matches!(
            rgb10_input_color(color),
            DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709 | DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
        )
}

unsafe fn supports_rgb10(
    device: &ID3D11Device,
    enumeration: &ID3D11VideoProcessorEnumerator,
    color: u32,
    input: DXGI_FORMAT,
) -> bool {
    let supports = |format, flag| {
        enumeration
            .CheckVideoProcessorFormat(format)
            .is_ok_and(|flags| flags & flag != 0)
    };
    if !supports(input, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32)
        || !supports(
            DXGI_FORMAT_R10G10B10A2_UNORM,
            D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32,
        )
    {
        return false;
    }
    let Ok(enumeration) = enumeration.cast::<ID3D11VideoProcessorEnumerator1>() else {
        return false;
    };
    match enumeration.CheckVideoProcessorFormatConversion(
        input,
        rgb10_input_color(color),
        DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    ) {
        Ok(supported) if supported.as_bool() => true,
        Ok(_) => {
            let adapter = device
                .cast::<IDXGIDevice>()
                .and_then(|d| d.GetAdapter())
                .and_then(|a| a.GetDesc());
            let Ok(adapter) = adapter else { return false };
            if !measured_y410_query_exception(adapter.VendorId, adapter.DeviceId, input, color) {
                return false;
            }
            // Called only during capability/processor setup, never per frame.
            // Actual input/output view creation, Blt and existing fallback still
            // decide whether the live decoder/rendering path can run.
            crate::event_log::record(
                "INFO",
                "video_rgb10_conversion_query_exception",
                serde_json::json!({
                    "vendor_id":adapter.VendorId,"device_id":adapter.DeviceId,
                    "input_format":"Y410","output_format":"R10G10B10A2_UNORM",
                    "input_color_space":rgb10_input_color(color).0,
                    "query_supported":false,"reason":"measured-intel-uhd770-y410-conversion"
                }),
            );
            true
        }
        Err(_) => false,
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            self.cleanup.0.ClearState();
        }
    }
}
impl Renderer {
    unsafe fn configure_vsr(&mut self, quality: u8) {
        if quality == 0 {
            return;
        }
        let effect = crate::video_upscale::Effect::new(&self.device);
        #[cfg(evoparseq_product)]
        let effect = effect.and_then(|_| {
            anyhow::ensure!(
                self.output_format == DXGI_FORMAT_R8G8B8A8_UNORM,
                "RTX swap chain unavailable"
            );
            crate::rtx::Vsr::new(&self.device, quality)
                .map(|sdk| crate::video_upscale::Effect::Sdk(Box::new(sdk)))
        });
        match effect {
            Ok(vsr) => {
                self.vsr_status = Some(vsr.ready_status());
                self.vsr = Some(vsr);
            }
            Err(error) => self.disable_vsr(error),
        }
    }
    fn disable_vsr(&mut self, _error: impl std::fmt::Display) {
        self.vsr = None;
        self.vsr_status = Some("Unavailable; normal GPU rendering");
        crate::event_log::record(
            "WARN",
            "video_vsr_fallback",
            serde_json::json!({"failed":true}),
        );
    }
    unsafe fn create_on_device(
        hwnd: HWND,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        mode: PresentationMode,
        compute: bool,
        rtx: bool,
    ) -> Result<Self> {
        let multithread: ID3D10Multithread = api("video-d3d11-multithread", device.cast())?;
        // Return value is the previous protection state, not success/failure.
        let _ = multithread.SetMultithreadProtected(true);
        let video_device = api("video-d3d11-video-device", device.cast())?;
        let video_context = api("video-d3d11-video-context", context.cast())?;
        let dxgi: IDXGIDevice = api("video-dxgi-device", device.cast())?;
        let adapter = api("video-adapter", dxgi.GetAdapter())?;
        let desc = api("video-adapter-desc", adapter.GetDesc())?;
        let adapter_name = String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .to_owned();
        let factory: IDXGIFactory2 = api("video-dxgi-factory", adapter.GetParent())?;
        // This checks the OS/driver presentation feature, not whether a panel
        // is currently scanning with VRR. No per-frame capability queries.
        let tearing_supported = mode == PresentationMode::Vrr
            && factory.cast::<IDXGIFactory5>().is_ok_and(|factory| {
                let mut supported = windows::core::BOOL(0);
                factory
                    .CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        &mut supported as *mut _ as *mut _,
                        std::mem::size_of_val(&supported) as u32,
                    )
                    .is_ok()
                    && supported.as_bool()
            });
        let size = (1024, 720);
        let rtx = rtx && !compute && desc.VendorId == 0x10de;
        let (effect, usage) = output_policy(compute, rtx);
        let mut desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: if compute || rtx {
                DXGI_FORMAT_R8G8B8A8_UNORM
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: usage,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: effect,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: (if mode == PresentationMode::Automatic && !compute {
                0
            } else {
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32
            }) | if tearing_supported {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
            } else {
                0
            },
            ..Default::default()
        };
        let requested_flags = desc.Flags;
        let (swap, flags) = api(
            "video-swapchain",
            timing_swapchain(requested_flags, |flags| {
                let mut candidate = desc;
                candidate.Flags = flags;
                factory.CreateSwapChainForHwnd(&device, hwnd, &candidate, None, None)
            })
            .or_else(|e| {
                if !rtx
                    || matches!(
                        e.code(),
                        DXGI_ERROR_DEVICE_REMOVED
                            | DXGI_ERROR_DEVICE_RESET
                            | DXGI_ERROR_DEVICE_HUNG
                    )
                {
                    return Err(e);
                }
                desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
                (desc.SwapEffect, desc.BufferUsage) = output_policy(false, false);
                timing_swapchain(requested_flags, |flags| {
                    let mut candidate = desc;
                    candidate.Flags = flags;
                    factory.CreateSwapChainForHwnd(&device, hwnd, &candidate, None, None)
                })
            }),
        )?;
        desc.Flags = flags;
        let allow_tearing = flags & DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32 != 0;
        let latency_event =
            if flags & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32 != 0 {
                swap.cast::<IDXGISwapChain2>().ok().and_then(|s| {
                    let handle = s.GetFrameLatencyWaitableObject();
                    let event = (!handle.is_invalid()).then(|| LatencyEvent(handle));
                    if s.SetMaximumFrameLatency(1).is_ok() {
                        event
                    } else {
                        None
                    }
                })
            } else {
                None
            };
        let fallback = flags != requested_flags
            || (mode != PresentationMode::Automatic && latency_event.is_none())
            || (mode == PresentationMode::Vrr && !allow_tearing);
        let timing_status = mode.timing_status(latency_event.is_some(), allow_tearing);
        if mode == PresentationMode::Vrr {
            crate::event_log::record(
                "INFO",
                "video_vrr_configured",
                serde_json::json!({
                    "dxgi_tearing_supported":tearing_supported,"swap_chain_allows_tearing":allow_tearing,
                    "queue_control":latency_event.is_some(),"panel_activation_verified":false,
                }),
            );
        }
        if compute {
            crate::event_log::record(
                "INFO",
                "evohevc_output_config",
                serde_json::json!({"mode":mode,"waitable":latency_event.is_some()}),
            );
        }
        if fallback {
            crate::event_log::record(
                "WARN",
                "video_presentation_timing_fallback",
                serde_json::json!({"requested":mode}),
            );
        }
        api(
            "video-disable-dxgi-alt-enter",
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER),
        )?;
        Ok(Self {
            vsr: None,
            vsr_status: None,
            #[cfg(evoparseq_product)]
            rtx_quality: 0,
            rotation: 0,
            rotation_context: None,
            timing_status,
            mode,
            allow_tearing,
            swap_flags: DXGI_SWAP_CHAIN_FLAG(desc.Flags as i32),
            latency_event,
            latency_slot: false,
            pending_present: false,
            #[cfg(evoparseq_product)]
            deferred_compute: None,
            #[cfg(evoparseq_product)]
            compute_log: None,
            last_present: None,
            device,
            video_device,
            video_context,
            swap,
            hwnd,
            adapter: adapter_name,
            verify_synthetic_pixels: false,
            synthetic_pixels_verified: false,
            #[cfg(test)]
            rgb10_ramp_levels: None,
            size,
            output_format: desc.Format,
            hdr: false,
            #[cfg(evoparseq_product)]
            av1_1080: false,
            ten_bit_attempted: false,
            ten_bit_fallback: None,
            processor: None,

            cleanup: ContextCleanup(context),
        })
    }
    // Offline synthetic fixture only. Live paths never map/read pixel buffers.
    #[cfg(test)]
    unsafe fn verify_pixels(&self, back: &ID3D11Texture2D, size: (u32, u32)) -> Result<bool> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        back.GetDesc(&mut desc);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        api(
            "video-probe-staging",
            self.device.CreateTexture2D(&desc, None, Some(&mut staging)),
        )?;
        let staging = staging.ok_or_else(|| unavailable("video-probe-staging-null"))?;
        let context = api("video-probe-context", self.device.GetImmediateContext())?;
        context.CopyResource(&staging, back);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        api(
            "video-probe-map",
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)),
        )?;
        let valid = !mapped.pData.is_null() && mapped.RowPitch >= size.0 * 4;
        let overlay_verified = if valid {
            let p = (mapped.pData as *const u8)
                .add(((size.1 / 16) * mapped.RowPitch + (size.0 / 16) * 4) as usize);
            *p < 4 && *p.add(1) < 4 && *p.add(2) > 250
        } else {
            false
        };
        let mut colors = std::collections::BTreeSet::new();
        if valid {
            for row in 1..8u32 {
                for col in 1..8u32 {
                    let x = col * size.0 / 8;
                    let y = row * size.1 / 8;
                    let p = (mapped.pData as *const u8).add((y * mapped.RowPitch + x * 4) as usize);
                    colors.insert([*p, *p.add(1), *p.add(2)]);
                }
            }
        }
        context.Unmap(&staging, 0);
        Ok(valid && colors.len() > 8 && overlay_verified)
    }

    // Synthetic ramp only, read before Present discards the backbuffer. This
    // diagnostic is never enabled for decoded live/account video.
    #[cfg(test)]
    unsafe fn count_rgb10_levels(&self, back: &ID3D11Texture2D) -> Result<usize> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        back.GetDesc(&mut desc);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        api(
            "video-rgb10-probe-staging",
            self.device.CreateTexture2D(&desc, None, Some(&mut staging)),
        )?;
        let staging = staging.ok_or_else(|| unavailable("video-rgb10-probe-staging-null"))?;
        let context = &self.cleanup.0;
        context.CopyResource(&staging, back);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        api(
            "video-rgb10-probe-map",
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)),
        )?;
        let mut levels = std::collections::BTreeSet::new();
        if !mapped.pData.is_null() && mapped.RowPitch >= desc.Width * 4 {
            let row = mapped
                .pData
                .cast::<u8>()
                .add((desc.Height / 2 * mapped.RowPitch) as usize);
            for x in 0..desc.Width as usize {
                let packed = std::ptr::read_unaligned(row.add(x * 4).cast::<u32>());
                levels.insert(packed & 1023);
            }
        }
        context.Unmap(&staging, 0);
        Ok(levels.len())
    }

    #[cfg(evoparseq_product)]
    unsafe fn compute_frame(
        &mut self,
        decoder: &mut crate::hevc_compute::Decoder,
        prepared: crate::hevc_compute::Prepared,
        shared: &Shared,
        fullscreen: bool,
    ) -> Result<Presentation> {
        // Never block the decode worker on DXGI. A single due successor can
        // supersede this conversion only when the output is already occupied.
        // New input supersedes any pending conversion. The decoder still
        // reconstructs every reference, even if its output would be obsolete.
        let pending = std::mem::take(&mut self.pending_present);
        let deferred = self.deferred_compute.take().is_some();
        if pending {
            update(shared, |s| {
                s.skip_compute(if deferred {
                    ComputeSkip::DeferredReplaced
                } else {
                    ComputeSkip::PresentReplaced
                })
            });
        }
        // Signal the existing bounded slot before touching the back buffer.
        // Reconstruction, conversion and reference rotation stay ordered on
        // the same immediate context. Check readiness after CABAC, not before.
        let size = self.compute_size()?;
        decoder
            .submit_prepared(prepared, None, Some((fullscreen, size)))
            .map_err(|_| unavailable("video-evohevc-input"))?;
        let (backlog, due) = {
            let queue = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            (
                queue.should_skip_display(),
                queue.compute_display_backlog(Instant::now()),
            )
        };
        let visible = size.0 != 0 && size.1 != 0;
        let ready = visible && !backlog && self.poll_slot(shared);
        match compute_output(visible, backlog, due, ready) {
            ComputeOutput::Draw => {
                let back = self.compute_target(size)?;
                decoder
                    .display_latest(&back, size)
                    .map_err(|_| unavailable("video-evohevc-output"))?;
                self.pending_present = true;
                Ok(self.try_present(shared)?.unwrap_or(Presentation::Busy))
            }
            action => {
                if action == ComputeOutput::Hidden {
                    return Ok(Presentation::NotVisible);
                }
                if action == ComputeOutput::Defer {
                    self.deferred_compute = Some(Instant::now());
                    self.pending_present = true;
                } else {
                    update(shared, |s| {
                        s.skip_compute(if backlog {
                            ComputeSkip::Backlog
                        } else {
                            ComputeSkip::BusySuccessor
                        })
                    });
                }
                Ok(Presentation::Busy)
            }
        }
    }
    #[cfg(evoparseq_product)]
    unsafe fn compute_size(&self) -> Result<(u32, u32)> {
        let mut rect = windows_sys::Win32::Foundation::RECT::default();
        if windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(self.hwnd.0, &mut rect) == 0 {
            return Err(unavailable("video-surface-size"));
        }
        let size = (
            (rect.right - rect.left).max(0) as u32,
            (rect.bottom - rect.top).max(0) as u32,
        );
        Ok(size)
    }
    #[cfg(evoparseq_product)]
    unsafe fn compute_target(&mut self, size: (u32, u32)) -> Result<ID3D11Texture2D> {
        if size != self.size {
            self.cleanup.0.ClearState();
            api(
                "video-swapchain-resize",
                self.swap
                    .ResizeBuffers(2, size.0, size.1, self.output_format, self.swap_flags),
            )?;
            self.size = size;
        }
        let back: ID3D11Texture2D = api("video-swapchain-buffer", self.swap.GetBuffer(0))?;
        Ok(back)
    }
    unsafe fn retry_output(
        &mut self,
        shared: &Shared,
        window: &crate::window::Window,
        generation: u64,
        after_cabac: bool,
    ) -> Result<bool> {
        Ok(record_retry(
            shared,
            self.try_present(shared)?,
            after_cabac,
            || {
                window.set_video_ready_for(generation, true);
            },
        ))
    }
    #[allow(clippy::too_many_arguments)] // GPU surface and its observed CPU-ready boundary.
    unsafe fn present_ready(
        &mut self,
        texture: &ID3D11Texture2D,
        subresource: u32,
        source: RECT,
        color: u32,
        shared: &Shared,
        window: &crate::window::Window,
        ready: Instant,
    ) -> Result<Presentation> {
        let dispatched = Instant::now();
        let (skip, successor_due) = {
            let mut q = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            q.report
                .local_timing
                .surface_dispatch
                .record(dispatched.duration_since(ready));
            let skip = q.should_skip_display();

            (skip, q.compute_display_backlog(dispatched))
        };
        // Reference decoding continues. No conversion/output write for stale
        // display updates; no waiting for a monitor on the decoder worker.
        let slot_ready = skip || self.poll_slot(shared);
        let skipped = skip || (!slot_ready && successor_due);
        // A skipped input cannot replace the pending backbuffer. Only the
        // conversion branch below can supersede an earlier display update.
        let result = if skipped {
            Ok(Presentation::Busy)
        } else {
            // Preserve the newest RGB output even if the display slot is busy.
            // Its later retry needs only Present, never another surface/copy.
            self.present_with_fallback(texture, subresource, source, color, shared, window)
        };
        update(shared, |s| {
            s.display_updates_skipped += u64::from(skipped);
            s.local_timing.output_service_ns = s
                .local_timing
                .output_service_ns
                .saturating_add(ready.elapsed().as_nanos())
        });
        result
    }
    unsafe fn poll_slot(&mut self, shared: &Shared) -> bool {
        if !self.latency_slot {
            if let Some(event) = &self.latency_event {
                match WaitForSingleObject(event.0, 0) {
                    WAIT_OBJECT_0 => self.latency_slot = true,
                    WAIT_TIMEOUT => {}
                    _ => self.disable_queue_control(shared),
                }
            }
        }
        self.latency_event.is_none() || self.latency_slot
    }
    fn disable_queue_control(&mut self, shared: &Shared) {
        self.latency_event = None;
        self.timing_status = self.mode.timing_status(false, self.allow_tearing);
        update(shared, |s| s.presentation_mode = Some(self.timing_status));
        crate::event_log::record(
            "WARN",
            "video_presentation_readiness_failed",
            serde_json::json!({}),
        );
    }
    unsafe fn try_present(&mut self, shared: &Shared) -> Result<Option<Presentation>> {
        if !self.poll_slot(shared) {
            return Ok(None);
        }
        let started = Instant::now();
        let was_tearing = self.allow_tearing;
        let status = timing_present(self.mode, &mut self.allow_tearing, |interval, flags| {
            self.swap.Present(interval, flags)
        });
        if was_tearing && !self.allow_tearing {
            self.timing_status = self.mode.timing_status(self.latency_event.is_some(), false);
            update(shared, |s| {
                s.presentation_mode = Some(self.timing_status);
                #[cfg(evoparseq_product)]
                s.reject_dxgi_tearing();
            });
            crate::event_log::record(
                "WARN",
                "video_vrr_fallback",
                serde_json::json!({"stage":"present_flag_rejected"}),
            );
        }
        update(shared, |s| {
            s.local_timing.present_call.record(started.elapsed());
            s.present_max_us = s
                .present_max_us
                .max(started.elapsed().as_micros().min(u64::MAX as u128) as u64);
        });
        let result = presentation_status(status)?;
        if result == Presentation::Presented {
            self.latency_slot = false;
            let now = Instant::now();
            if let Some(previous) = self.last_present.replace(now) {
                update(shared, |s| {
                    let interval = now.duration_since(previous);
                    #[cfg(evoparseq_product)]
                    let refreshing = interval >= Duration::from_millis(25)
                        && evoparseq_core::diagnostics::active_relay_refreshes() > 0;
                    #[cfg(not(evoparseq_product))]
                    let refreshing = false;
                    if interval >= Duration::from_millis(25)
                        && s.codec == Some(crate::video_stream::Codec::Av1)
                    {
                        s.record_av1_gap(now, interval);
                    }
                    s.record_present_gap(interval, refreshing)
                });
            }
        }
        self.pending_present = result == Presentation::Busy;
        Ok(Some(result))
    }
    unsafe fn present_with_fallback(
        &mut self,
        texture: &ID3D11Texture2D,
        subresource: u32,
        source: RECT,
        color: u32,
        shared: &Shared,
        _window: &crate::window::Window,
    ) -> Result<Presentation> {
        self.ten_bit_attempted = false;
        let result = retry_rejected_vsr(|rejection| {
            if let Some(error) = rejection {
                // The failed frame has released its backbuffer references.
                self.pending_present = false;
                self.cleanup.0.ClearState();
                self.disable_vsr(error.hresult.as_deref().unwrap_or(error.stage));
                self.processor = None;
                update(shared, |s| s.vsr_status = self.vsr_status);
            }
            let outcome = self.present_frame(texture, subresource, source, color, shared);
            #[cfg(evoparseq_product)]
            if matches!(self.vsr, Some(crate::video_upscale::Effect::Sdk(_)))
                && outcome.as_ref().is_err_and(processor_output_rejected)
            {
                api("video-processor-blt", self.device.GetDeviceRemovedReason())?;
                return Err(unavailable(VSR_RETRY));
            }
            outcome
        });
        // Retry only a rejected 10-bit output operation, never a lost device or
        // decoder error. The decoded P010 surface is retained; no re-decode/copy.
        match result {
            Err(error)
                if !self.hdr
                    && self.ten_bit_attempted
                    && self.ten_bit_fallback.is_none()
                    && processor_output_rejected(&error)
                    && {
                        let mut input = D3D11_TEXTURE2D_DESC::default();
                        texture.GetDesc(&mut input);
                        input.Format == DXGI_FORMAT_P010
                    } =>
            {
                self.ten_bit_fallback = Some(format!(
                    "{}: {}",
                    error.stage,
                    error.hresult.as_deref().unwrap_or("unsupported")
                ));
                self.processor = None;
                self.present_frame(texture, subresource, source, color, shared)
            }
            other => other,
        }
    }

    unsafe fn present_frame(
        &mut self,
        texture: &ID3D11Texture2D,
        subresource: u32,
        source: RECT,
        color: u32,
        shared: &Shared,
    ) -> Result<Presentation> {
        let prepare_started = Instant::now();
        let width = (source.right - source.left) as u32;
        let height = (source.bottom - source.top) as u32;
        let mut td = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut td);
        validate_processor_texture(&td, subresource, (width, height))?;
        let mut rect = windows_sys::Win32::Foundation::RECT::default();
        if windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(self.hwnd.0, &mut rect) == 0 {
            return Err(unavailable("video-surface-size"));
        }
        let size = (
            (rect.right - rect.left).max(1) as u32,
            (rect.bottom - rect.top).max(1) as u32,
        );
        let nvidia = matches!(self.vsr, Some(crate::video_upscale::Effect::Nvidia));
        let frame = ProcessorFrame::new(&td, (width, height), self.rotation, size, color, nvidia)?;
        let ProcessorFrame {
            source_size,
            rect: [left, top, right, bottom],
            #[cfg(feature = "vendor-video")]
            upscale,
            #[cfg(not(feature = "vendor-video"))]
                upscale: _,
            key,
        } = frame;
        #[cfg(evoparseq_product)]
        let sdk_requested =
            frame.upscale && matches!(self.vsr, Some(crate::video_upscale::Effect::Sdk(_)));
        #[cfg(not(evoparseq_product))]
        let sdk_requested = false;
        let processor_size = if sdk_requested { source_size } else { size };
        if self
            .processor
            .as_ref()
            .is_none_or(|p| p.key != key || p.output_size != processor_size)
        {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: td.Width,
                InputHeight: td.Height,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: processor_size.0,
                OutputHeight: processor_size.1,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumeration = api(
                "video-processor-enumerate",
                self.video_device.CreateVideoProcessorEnumerator(&desc),
            )?;
            let mut output_format = DXGI_FORMAT_B8G8R8A8_UNORM;
            #[cfg(evoparseq_product)]
            if matches!(self.vsr, Some(crate::video_upscale::Effect::Sdk(_))) {
                output_format = DXGI_FORMAT_R8G8B8A8_UNORM;
            }
            if self.hdr {
                if !matches!(td.Format, DXGI_FORMAT_P010 | DXGI_FORMAT_Y410)
                    || !api(
                        "video-hdr-conversion",
                        api(
                            "video-hdr-enumerator",
                            enumeration.cast::<ID3D11VideoProcessorEnumerator1>(),
                        )?
                        .CheckVideoProcessorFormatConversion(
                            td.Format,
                            DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
                            DXGI_FORMAT_R10G10B10A2_UNORM,
                            DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                        ),
                    )?
                    .as_bool()
                {
                    return Err(unavailable("video-hdr-conversion"));
                }
                output_format = DXGI_FORMAT_R10G10B10A2_UNORM;
            } else if td.Format == DXGI_FORMAT_Y410
                || (td.Format == DXGI_FORMAT_P010 && self.ten_bit_fallback.is_none())
            {
                if supports_rgb10(&self.device, &enumeration, color, td.Format) {
                    self.ten_bit_attempted = true;
                    output_format = DXGI_FORMAT_R10G10B10A2_UNORM;
                } else {
                    if td.Format == DXGI_FORMAT_Y410 {
                        return Err(unavailable("video-444-rgb10-unavailable"));
                    }
                    self.ten_bit_fallback = Some("P010 to RGB10 SDR conversion unavailable".into());
                }
            }
            if size != self.size || output_format != self.output_format {
                #[cfg(evoparseq_product)]
                if let Some(crate::video_upscale::Effect::Sdk(sdk)) = &mut self.vsr {
                    sdk.release_output();
                    self.pending_present = false;
                }
                // Drop every backbuffer view and unbind the GUI render target
                // before changing size/precision. No intermediate RGB texture.
                self.processor = None;
                self.cleanup.0.ClearState();
                api(
                    "video-swapchain-resize",
                    self.swap
                        .ResizeBuffers(2, size.0, size.1, output_format, self.swap_flags),
                )?;
                self.size = size;
                self.output_format = output_format;
            }
            if output_format == DXGI_FORMAT_R10G10B10A2_UNORM {
                let swap: IDXGISwapChain3 = api("video-output-colorspace", self.swap.cast())?;
                if api(
                    "video-output-colorspace",
                    swap.CheckColorSpaceSupport(if self.hdr {
                        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                    } else {
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                    }),
                )? & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32
                    == 0
                {
                    return Err(unavailable("video-output-colorspace"));
                }
                // HDR is enabled only for the negotiated PQ path.
                api(
                    "video-output-colorspace",
                    swap.SetColorSpace1(if self.hdr {
                        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                    } else {
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                    }),
                )?;
            }
            let processor = api(
                "video-processor-create",
                self.video_device.CreateVideoProcessor(&enumeration, 0),
            )?;
            let request = NvidiaVsrRequest::configure(
                key.6,
                |enabled| {
                    self.video_context
                        .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, enabled)
                },
                || crate::nvidia_vsr::request(&self.video_context, &processor),
                || self.device.GetDeviceRemovedReason(),
            )?;
            let nvidia_vsr_requested = matches!(request, NvidiaVsrRequest::Accepted);
            if let NvidiaVsrRequest::Rejected(error) = request {
                self.disable_vsr(error);
            }
            update(shared, |s| {
                s.auto_processing_disabled = !self
                    .video_context
                    .VideoProcessorGetStreamAutoProcessingMode(&processor, 0)
                    .as_bool();
            });
            self.processor = Some(ProcessorCache {
                output_size: processor_size,
                rotation_set: false,
                nvidia_vsr_requested,
                enumeration,
                processor,
                key,
                inputs: Vec::new(),
                outputs: Vec::new(),
            });
        }
        self.ten_bit_attempted |= self.output_format == DXGI_FORMAT_R10G10B10A2_UNORM;
        let back: ID3D11Texture2D = api("video-backbuffer", self.swap.GetBuffer(0))?;
        if let Some(status) = frame.inactive_vsr(self.vsr.is_some(), nvidia) {
            self.vsr_status = Some(status);
            #[cfg(evoparseq_product)]
            if let Some(crate::video_upscale::Effect::Sdk(sdk)) = &mut self.vsr {
                sdk.release_output();
            }
        }
        #[cfg(feature = "vendor-video")]
        let mut vsr_output = None;
        #[cfg(not(feature = "vendor-video"))]
        let vsr_output: Option<ID3D11Texture2D> = None;
        #[cfg(feature = "vendor-video")]
        let conversion_target = if upscale {
            if let Some(crate::video_upscale::Effect::Intel(vsr)) = &mut self.vsr {
                let setup = vsr.needs_setup(source_size, size, [left, top, right, bottom]);
                if setup {
                    shared
                        .0
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .optional_setup(true);
                }
                let result = vsr.prepare(
                    source_size,
                    size,
                    [left, top, right, bottom],
                    self.output_format,
                );
                if setup {
                    shared
                        .0
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .optional_setup(false);
                }
                match result {
                    Ok((input, output)) => {
                        vsr_output = Some(output);
                        input
                    }
                    Err(error) => {
                        self.disable_vsr(error);
                        back.clone()
                    }
                }
            } else {
                back.clone()
            }
        } else {
            back.clone()
        };
        #[cfg(not(feature = "vendor-video"))]
        let conversion_target = back.clone();
        #[cfg(evoparseq_product)]
        let sdk_target = if frame.upscale {
            if let Some(crate::video_upscale::Effect::Sdk(sdk)) = &mut self.vsr {
                match sdk.prepare(&self.device, source_size, self.output_format) {
                    Ok(resources) => Some(resources.input.clone()),
                    Err(_) => {
                        api("video-processor-blt", self.device.GetDeviceRemovedReason())?;
                        return Err(unavailable(VSR_RETRY));
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        #[cfg(evoparseq_product)]
        let sdk_active = sdk_target.is_some();
        #[cfg(evoparseq_product)]
        let conversion_target = sdk_target.unwrap_or(conversion_target);
        #[cfg(not(evoparseq_product))]
        let sdk_active = false;
        let source_target = vsr_output.is_some() || sdk_active;
        let cached = self.processor.as_mut().unwrap();
        let enumeration = &cached.enumeration;
        let processor = &cached.processor;
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: subresource,
                },
            },
            ..Default::default()
        };
        let input = if let Some((_, _, view)) = cached
            .inputs
            .iter()
            .find(|(resource, slice, _)| resource == texture && *slice == subresource)
        {
            view.clone()
        } else {
            let mut input = None;
            api(
                "video-processor-input-view",
                self.video_device.CreateVideoProcessorInputView(
                    texture,
                    enumeration,
                    &input_desc,
                    Some(&mut input),
                ),
            )?;
            let input = input.ok_or_else(|| unavailable("video-processor-null-input"))?;
            // Bound retained views even if a driver rotates its texture pool.
            if cached.inputs.len() == 32 {
                cached.inputs.remove(0);
            }
            cached
                .inputs
                .push((texture.clone(), subresource, input.clone()));
            update(shared, |s| s.input_views_created += 1);
            input
        };
        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let output = if let Some((_, view)) = cached
            .outputs
            .iter()
            .find(|(resource, _)| resource == &conversion_target)
        {
            view.clone()
        } else {
            let mut output = None;
            api(
                "video-processor-output-view",
                self.video_device.CreateVideoProcessorOutputView(
                    &conversion_target,
                    enumeration,
                    &output_desc,
                    Some(&mut output),
                ),
            )?;
            let output = output.ok_or_else(|| unavailable("video-processor-null-output"))?;
            if cached.outputs.len() == 2 {
                cached.outputs.remove(0);
            }
            cached
                .outputs
                .push((conversion_target.clone(), output.clone()));
            update(shared, |s| s.output_views_created += 1);
            output
        };
        // Preserve aspect ratio and letterbox on the GPU, without CPU pixels.
        let (left, top, right, bottom) = if source_target {
            (0, 0, source_size.0 as i32, source_size.1 as i32)
        } else {
            (left, top, right, bottom)
        };
        let target = RECT {
            left,
            top,
            right,
            bottom,
        };
        let full = RECT {
            left: 0,
            top: 0,
            right: if source_target { source_size.0 } else { size.0 } as i32,
            bottom: if source_target { source_size.1 } else { size.1 } as i32,
        };
        self.video_context
            .VideoProcessorSetOutputTargetRect(processor, true, Some(&full));
        self.video_context
            .VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&source));
        self.video_context
            .VideoProcessorSetStreamDestRect(processor, 0, true, Some(&target));
        if self.rotation != 0 && !cached.rotation_set {
            if self.rotation_context.is_none() {
                self.rotation_context =
                    Some(api("video-rotation-interface", self.video_context.cast())?);
            }
            let context = self.rotation_context.as_ref().unwrap();
            let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
            api(
                "video-rotation-capabilities",
                enumeration.GetVideoProcessorCaps(&mut caps),
            )?;
            if caps.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION.0 as u32 == 0 {
                return Err(unavailable("video-rotation-unsupported"));
            }
            let turn = match self.rotation {
                1 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
                2 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
                _ => D3D11_VIDEO_PROCESSOR_ROTATION_270,
            };
            context.VideoProcessorSetStreamRotation(processor, 0, true, turn);
            cached.rotation_set = true;
        }
        self.video_context.VideoProcessorSetStreamFrameFormat(
            processor,
            0,
            D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        );
        // Standard video default: BT.709 limited input, full-range RGB output.
        if self.hdr {
            let ctx: ID3D11VideoContext1 = api("video-hdr-context", self.video_context.cast())?;
            ctx.VideoProcessorSetStreamColorSpace1(
                processor,
                0,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
            );
            ctx.VideoProcessorSetOutputColorSpace1(
                processor,
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
            );
        } else {
            self.video_context.VideoProcessorSetStreamColorSpace(
                processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: color },
            );
            self.video_context.VideoProcessorSetOutputColorSpace(
                processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 },
            );
        }
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(input)),
            ..Default::default()
        };
        let result = self.video_context.VideoProcessorBlt(
            processor,
            &output,
            0,
            std::slice::from_ref(&stream),
        );
        ManuallyDrop::drop(&mut stream.pInputSurface);
        let driver_vsr = cached.nvidia_vsr_requested;
        vsr_blt_result(result, driver_vsr || sdk_active, || {
            self.device.GetDeviceRemovedReason()
        })?;
        #[cfg(evoparseq_product)]
        if sdk_active {
            if let Some(crate::video_upscale::Effect::Sdk(sdk)) = &mut self.vsr {
                // NGX preserves the D3D11 immediate context. Do not clear the
                // decoder's shared state between a successful evaluation and Present.
                if sdk
                    .evaluate(&self.cleanup.0, &back, size, frame.rect)
                    .is_err()
                {
                    api("video-processor-blt", self.device.GetDeviceRemovedReason())?;
                    return Err(unavailable(VSR_RETRY));
                }
                self.vsr_status = Some("Active: NVIDIA RTX Video SDK");
            }
        }
        if driver_vsr {
            self.vsr_status = Some("Requested: NVIDIA driver VSR; verify in NVIDIA App");
        }
        #[cfg(feature = "vendor-video")]
        if let (Some(vsr_output), Some(crate::video_upscale::Effect::Intel(vsr))) =
            (vsr_output, &mut self.vsr)
        {
            let warming = vsr.warming();
            if warming {
                shared
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .optional_setup(true);
            }
            let result = vsr.evaluate(&self.cleanup.0);
            if warming {
                shared
                    .0
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .optional_setup(false);
            }
            self.cleanup.0.ClearState();
            if let Err(error) = result {
                self.disable_vsr(error);
                self.processor = None;
                update(shared, |s| s.vsr_status = self.vsr_status);
                // Let this call's backbuffer references drop before resizing to
                // the normal format on the next frame. No decoder reset.
                return Ok(Presentation::Busy);
            }
            self.cleanup.0.CopySubresourceRegion(
                &back,
                0,
                0,
                0,
                0,
                &vsr_output,
                0,
                Some(&intel_output_region(size)),
            );
            if self.vsr_status != Some("Active: GPU processing; may increase latency") {
                crate::event_log::record(
                    "INFO",
                    "video_vsr_active",
                    serde_json::json!({"vendor":"Intel","app_cpu_pixel_copy":false,"gpu_output_copy":true,"source_width":source_size.0,"source_height":source_size.1}),
                );
            }
            self.vsr_status = Some("Active: GPU processing; may increase latency");
        }
        update(shared, |s| {
            s.vsr_status = self.vsr_status;
            #[cfg(evoparseq_product)]
            {
                s.rtx = match &self.vsr {
                    Some(crate::video_upscale::Effect::Sdk(sdk)) if sdk_active => Some(sdk.report),
                    _ if self.rtx_quality != 0 => Some(crate::video_output::RtxReport {
                        quality: self.rtx_quality,
                        source: [source_size.0, source_size.1],
                        target: [
                            (frame.rect[2] - frame.rect[0]) as u32,
                            (frame.rect[3] - frame.rect[1]) as u32,
                        ],
                        state: if self.vsr.is_some() {
                            "No upscale"
                        } else {
                            "Fallback"
                        },
                        ..Default::default()
                    }),
                    _ => None,
                };
            }
            s.display_rgb_bit_depth =
                Some(if self.output_format == DXGI_FORMAT_R10G10B10A2_UNORM {
                    10
                } else {
                    8
                });
            s.display_output_fallback = if matches!(td.Format, DXGI_FORMAT_P010 | DXGI_FORMAT_Y410)
            {
                self.ten_bit_fallback.clone()
            } else {
                None
            };
        });

        #[cfg(test)]
        if self.verify_synthetic_pixels && !self.synthetic_pixels_verified {
            self.synthetic_pixels_verified = self.verify_pixels(&back, size)?;
        }
        #[cfg(test)]
        if self.rgb10_ramp_levels.is_some() && self.output_format == DXGI_FORMAT_R10G10B10A2_UNORM {
            self.rgb10_ramp_levels = Some(self.count_rgb10_levels(&back)?);
        }
        // The converted backbuffer can be retried while input is idle. Never
        // retain a decoded surface or repeat conversion just for a busy Present.
        let replaced = std::mem::replace(&mut self.pending_present, true);
        update(shared, |s| {
            s.display_updates_skipped += u64::from(replaced);
            s.local_timing
                .presentation_prepare
                .record(prepare_started.elapsed());
        });
        Ok(self.try_present(shared)?.unwrap_or(Presentation::Busy))
    }
}

pub(crate) fn display_extents(width: u32, height: u32, rotation: u8) -> (u32, u32) {
    if rotation & 1 != 0 {
        (height, width)
    } else {
        (width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retry_state() -> Shared {
        Arc::new((Mutex::new(Queue::default()), Condvar::new(), None))
    }
    #[test]
    fn only_a_visible_retry_publishes_video_and_counts_a_present() {
        let shared = retry_state();
        let mut notifications = 0;
        for (result, cabac, consumed) in [
            (None, false, false),
            (Some(Presentation::Busy), true, false),
            (Some(Presentation::NotVisible), true, true),
            (Some(Presentation::Presented), false, true),
            (Some(Presentation::Presented), true, true),
        ] {
            assert_eq!(
                record_retry(&shared, result, cabac, || notifications += 1),
                consumed
            );
        }
        assert_eq!(notifications, 2);
        let q = shared.0.lock().unwrap();
        assert_eq!(q.report.frames_presented, 2);
        assert_eq!(q.report.post_cabac_presents, 1);
        assert_eq!(q.report.presentations_not_visible, 1);
        assert_eq!(q.report.display_updates_skipped, 0);
    }
    #[test]
    fn retry_keeps_random_access_and_due_frames_ahead_of_older_output() {
        let shared = retry_state();
        let mut q = Queue::default();
        assert!(q.submit(&[1], true, false, 0));
        let mut frame = q.pop().unwrap();
        assert!(retry_before_feed(&shared, None));
        assert!(!retry_before_feed(&shared, Some(&frame)));
        frame.idr = false;
        frame.picture = false;
        assert!(!retry_before_feed(&shared, Some(&frame)));
        frame.picture = true;
        frame.present_at = Some(Instant::now() + Duration::from_secs(60));
        assert!(retry_before_feed(&shared, Some(&frame)));
        #[cfg(evoparseq_product)]
        assert!(retry_after_work(&shared, &frame));
        assert!(shared.0.lock().unwrap().submit(&[1], true, false, 0));
        assert!(!retry_before_feed(&shared, Some(&frame)));
        #[cfg(evoparseq_product)]
        assert!(!retry_after_work(&shared, &frame));
    }
    #[test]
    fn experimental_pipeline_reports_decoder_failures_without_changing_native_filter() {
        let window = crate::window::Window::create_native().unwrap();
        let surface_generation = window.begin_video();
        // Isolated queue, no decoder/GPU worker, credentials or network.
        let shared = Arc::new((
            Mutex::new(Queue::with_display_policy(
                crate::video_output::DisplayCatchUpPolicy::Fixed,
            )),
            Condvar::new(),
            None,
        ));
        let pipeline = Pipeline {
            shared,
            started: Instant::now(),
            window: window.clone(),
            surface_generation,
        };
        assert_eq!(pipeline.failure(), None);
        for stage in [
            "video-create-decoder",
            "video-create-renderer",
            "video-native-synthetic-failure",
        ] {
            pipeline.shared.0.lock().unwrap().report.failure_stage = Some(stage);
            assert_eq!(pipeline.failure(), Some(stage));
            assert_eq!(
                pipeline.native_failure(),
                stage.starts_with("video-native-").then_some(stage)
            );
        }
        drop(pipeline);
        window.close();
    }

    #[test]
    fn nvidia_vsr_requests_only_upscaled_nv12_or_p010() {
        for format in [DXGI_FORMAT_NV12, DXGI_FORMAT_P010] {
            assert!(nvidia_vsr_eligible(true, true, format));
            assert!(!nvidia_vsr_eligible(false, true, format));
            assert!(!nvidia_vsr_eligible(true, false, format));
        }
        assert!(!nvidia_vsr_eligible(true, true, DXGI_FORMAT_Y410));
    }

    #[test]
    fn processor_frame_keys_track_rotation_crop_and_letterbox_upscale() {
        let mut texture = D3D11_TEXTURE2D_DESC {
            Width: 640,
            Height: 368,
            Format: DXGI_FORMAT_NV12,
            ..Default::default()
        };
        let frame = ProcessorFrame::new(&texture, (640, 360), 1, (1000, 1280), 0, true).unwrap();
        assert_eq!(frame.source_size, (360, 640));
        assert_eq!(frame.rect, [140, 0, 860, 1280]);
        assert!(frame.upscale);
        assert_eq!(frame.key, (640, 368, 1000, 1280, DXGI_FORMAT_NV12, 0, true));
        assert!(frame.inactive_vsr(true, true).is_none());

        // Same texture, surface and color, different visible aperture. Reusing
        // the old key would keep the driver request enabled on a downscale.
        let large_texture = D3D11_TEXTURE2D_DESC {
            Width: 1920,
            Height: 1088,
            ..texture
        };
        let cropped =
            ProcessorFrame::new(&large_texture, (640, 360), 0, (1000, 720), 0, true).unwrap();
        let full =
            ProcessorFrame::new(&large_texture, (1920, 1080), 0, (1000, 720), 0, true).unwrap();
        assert!(cropped.key.6);
        assert!(!full.key.6);
        assert!(!full.upscale);
        assert_eq!(
            full.inactive_vsr(true, false),
            Some("Inactive: viewport does not upscale the video")
        );
        assert!(full.inactive_vsr(false, false).is_none());

        texture.Format = DXGI_FORMAT_Y410;
        let y410 = ProcessorFrame::new(&texture, (640, 360), 1, (1000, 1280), 0, true).unwrap();
        assert!(!y410.key.6);
        assert!(y410.upscale);
        assert_eq!(
            y410.inactive_vsr(true, true),
            Some("Inactive: NVIDIA driver VSR requires NV12 or P010 video")
        );
        assert!(ProcessorFrame::new(&texture, (640, 360), 1, (0, 1280), 0, true).is_err());
    }

    #[cfg(feature = "vendor-video")]
    #[test]
    fn intel_output_copy_uses_visible_client_pixels_not_texture_alignment() {
        let frame = intel_output_region((1279, 719));
        assert_eq!([frame.left, frame.top, frame.front], [0, 0, 0]);
        assert_eq!([frame.right, frame.bottom, frame.back], [1279, 719, 1]);
    }

    #[test]
    fn processor_restores_auto_processing_on_rejection_and_preserves_device_loss() {
        use windows::Win32::Foundation::E_INVALIDARG;
        let mut auto = Vec::new();
        let skip = NvidiaVsrRequest::configure(
            false,
            |enabled| auto.push(enabled),
            || unreachable!(),
            || unreachable!(),
        )
        .unwrap();
        assert!(matches!(skip, NvidiaVsrRequest::Skipped));
        assert_eq!(auto, [false]);

        auto.clear();
        let accept = NvidiaVsrRequest::configure(
            true,
            |enabled| auto.push(enabled),
            || Ok(()),
            || unreachable!(),
        )
        .unwrap();
        assert!(matches!(accept, NvidiaVsrRequest::Accepted));
        assert_eq!(auto, [true]);

        auto.clear();
        let reject = NvidiaVsrRequest::configure(
            true,
            |enabled| auto.push(enabled),
            || Err(E_INVALIDARG.into()),
            || Ok(()),
        )
        .unwrap();
        assert!(
            matches!(reject, NvidiaVsrRequest::Rejected(error) if error.code() == E_INVALIDARG)
        );
        assert_eq!(auto, [true, false]);

        auto.clear();
        let removed = NvidiaVsrRequest::configure(
            true,
            |enabled| auto.push(enabled),
            || Err(E_INVALIDARG.into()),
            || Err(DXGI_ERROR_DEVICE_REMOVED.into()),
        )
        .err()
        .unwrap();
        assert_eq!(removed.stage, "video-processor-vsr");
        assert_eq!(removed.hresult.as_deref(), Some("0x887A0005"));
        assert_eq!(auto, [true]);
    }

    #[test]
    fn nvidia_vsr_blit_preserves_device_loss_and_normal_errors() {
        use windows::Win32::Foundation::E_INVALIDARG;

        vsr_blt_result(Ok(()), true, || {
            panic!("healthy blit must not query the device")
        })
        .unwrap();
        let rejected = || Err(E_INVALIDARG.into());
        let normal_error = vsr_blt_result(rejected(), false, || panic!("normal blit")).unwrap_err();
        assert_eq!(normal_error.stage, "video-processor-blt");

        let retry = vsr_blt_result(rejected(), true, || Ok(())).unwrap_err();
        assert_eq!(retry.stage, VSR_RETRY);
        assert_eq!(retry.hresult, normal_error.hresult);

        let removed =
            vsr_blt_result(rejected(), true, || Err(DXGI_ERROR_DEVICE_REMOVED.into())).unwrap_err();
        assert_eq!(removed.stage, "video-processor-blt");
        assert_eq!(removed.hresult.as_deref(), Some("0x887A0005"));
    }

    #[test]
    fn nvidia_vsr_retries_only_a_rejected_vsr_frame() {
        let mut calls = 0;
        let frame = retry_rejected_vsr(|rejection| {
            calls += 1;
            if calls == 1 {
                assert!(rejection.is_none());
                Err(unavailable(VSR_RETRY))
            } else {
                assert_eq!(rejection.unwrap().stage, VSR_RETRY);
                Ok(42)
            }
        })
        .unwrap();
        assert_eq!((frame, calls), (42, 2));

        for (stage, expected_calls) in
            [("video-processor-blt", 1), ("video-processor-vsr-retry", 2)]
        {
            let mut calls = 0;
            let error = retry_rejected_vsr::<()>(|_| {
                calls += 1;
                Err(unavailable(stage))
            })
            .unwrap_err();
            assert_eq!((error.stage, calls), (stage, expected_calls));
        }
    }

    #[test]
    fn vrr_creation_falls_back_in_order_without_hiding_device_loss() {
        let wait = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
        let tear = DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32;
        for accepted in [wait | tear, wait, 0] {
            let mut attempts = Vec::new();
            let (swap, flags) = timing_swapchain(wait | tear, |flags| {
                attempts.push(flags);
                if flags == accepted {
                    Ok(42)
                } else {
                    Err(windows::core::Error::from_hresult(DXGI_ERROR_INVALID_CALL))
                }
            })
            .unwrap();
            assert_eq!(swap, 42);
            assert_eq!(flags, accepted);
            assert_eq!(
                attempts,
                match accepted {
                    n if n == wait | tear => vec![wait | tear],
                    n if n == wait => vec![wait | tear, wait],
                    _ => vec![wait | tear, wait, 0],
                }
            );
        }
        let mut attempts = 0;
        let result = timing_swapchain::<()>(wait | tear, |_| {
            attempts += 1;
            Err(windows::core::Error::from_hresult(
                DXGI_ERROR_DEVICE_REMOVED,
            ))
        });
        assert_eq!(result.unwrap_err().code(), DXGI_ERROR_DEVICE_REMOVED);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn vrr_present_flags_never_mix_with_vsync_and_only_rejected_flags_retry() {
        for mode in PresentationMode::ALL {
            let mut allow = mode == PresentationMode::Vrr;
            let mut calls = Vec::new();
            let status = timing_present(mode, &mut allow, |interval, flags| {
                calls.push((interval, flags));
                windows::core::HRESULT(0)
            });
            assert_eq!(status, windows::core::HRESULT(0));
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, u32::from(mode == PresentationMode::Vsync));
            assert_eq!(
                calls[0].1 .0 & DXGI_PRESENT_ALLOW_TEARING.0 != 0,
                mode == PresentationMode::Vrr
            );
            assert_ne!(calls[0].1 .0 & DXGI_PRESENT_DO_NOT_WAIT.0, 0);
        }
        for first in [
            DXGI_ERROR_INVALID_CALL,
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_WAS_STILL_DRAWING,
            windows::Win32::Foundation::DXGI_STATUS_OCCLUDED,
        ] {
            let mut calls = Vec::new();
            let mut allow = true;
            let status = timing_present(PresentationMode::Vrr, &mut allow, |interval, flags| {
                calls.push((interval, flags));
                if calls.len() == 1 {
                    first
                } else {
                    windows::core::HRESULT(0)
                }
            });
            if first == DXGI_ERROR_INVALID_CALL {
                assert_eq!(calls.len(), 2);
                assert!(!allow);
                assert_eq!(calls[1], (0, DXGI_PRESENT_DO_NOT_WAIT));
                assert_eq!(status, windows::core::HRESULT(0));
            } else {
                assert_eq!(calls.len(), 1);
                assert!(allow);
                assert_eq!(status, first);
            }
        }
    }
    #[test]
    fn display_wait_prioritizes_input_without_consuming_the_display_signal() {
        let wake = WorkerWake::create().expect("input event");
        let display = LatencyEvent(unsafe { CreateEventW(None, false, false, None).unwrap() });
        assert!(wake.arm());
        wake.notify();
        unsafe {
            SetEvent(display.0).unwrap();
            assert_eq!(wake.wait(display.0, None).unwrap(), DisplayWake::Input);
            assert!(wake.arm());
            assert_eq!(wake.wait(display.0, None).unwrap(), DisplayWake::Display);
            // The worker caches this consumed signal in latency_slot instead
            // of polling the auto-reset object a second time and losing it.
            assert_eq!(WaitForSingleObject(display.0, 0), WAIT_TIMEOUT);
        }
    }
    #[test]
    fn display_wait_respects_the_next_decode_deadline() {
        let wake = WorkerWake::create().unwrap();
        let display = LatencyEvent(unsafe { CreateEventW(None, false, false, None).unwrap() });
        assert!(wake.arm());
        unsafe {
            assert_eq!(
                wake.wait(display.0, Some(Duration::ZERO)).unwrap(),
                DisplayWake::Timeout
            );
            SetEvent(display.0).unwrap();
            assert_eq!(
                wake.wait(display.0, Some(Duration::from_millis(32)))
                    .unwrap(),
                DisplayWake::Display
            );
        }
    }
    #[test]
    fn new_input_interrupts_an_unsignalled_display_wait() {
        let wake = Arc::new(WorkerWake::create().expect("input event"));
        let display = LatencyEvent(unsafe { CreateEventW(None, false, false, None).unwrap() });
        assert!(wake.arm());
        let producer = wake.clone();
        let thread = std::thread::spawn(move || producer.notify());
        // The typed result distinguishes a queue wake from the safety timeout.
        assert_eq!(
            unsafe { wake.wait(display.0, None).unwrap() },
            DisplayWake::Input
        );
        thread.join().unwrap();
        assert_eq!(unsafe { WaitForSingleObject(display.0, 0) }, WAIT_TIMEOUT);
    }
    #[test]
    fn rgb10_fallback_never_swallows_device_loss_or_decoder_errors() {
        let rejected = api::<()>(
            "video-processor-blt",
            Err(windows::Win32::Foundation::E_INVALIDARG.into()),
        )
        .unwrap_err();
        assert!(processor_output_rejected(&rejected));
        for status in [
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_HUNG,
            DXGI_ERROR_DEVICE_RESET,
        ] {
            let error = api::<()>("video-processor-blt", Err(status.into())).unwrap_err();
            assert!(!processor_output_rejected(&error));
        }
        assert!(!processor_output_rejected(&unavailable(
            "video-process-output"
        )));
        assert!(!processor_output_rejected(&unavailable(
            "video-processor-input-view"
        )));
        assert!(processor_output_rejected(&unavailable(
            "video-output-colorspace"
        )));
    }
    #[test]
    fn measured_y410_exception_does_not_relax_other_adapters_formats_or_matrices() {
        for nominal in [1, 2] {
            let color = crate::video_color::processor_color(Some(1), Some(nominal));
            assert!(measured_y410_query_exception(
                0x8086,
                0xA780,
                DXGI_FORMAT_Y410,
                color
            ));
            for (vendor, device, format) in [
                (0x10DE, 0xA780, DXGI_FORMAT_Y410),
                (0x1002, 0xA780, DXGI_FORMAT_Y410),
                (0x8086, 0xFFFF, DXGI_FORMAT_Y410),
                (0x8086, 0xA780, DXGI_FORMAT_P010),
                (0x8086, 0xA780, DXGI_FORMAT_NV12),
                (0x8086, 0xA780, DXGI_FORMAT_AYUV),
            ] {
                assert!(!measured_y410_query_exception(
                    vendor, device, format, color
                ));
            }
            assert!(!measured_y410_query_exception(
                0x8086,
                0xA780,
                DXGI_FORMAT_Y410,
                crate::video_color::processor_color(Some(2), Some(nominal)),
            ));
        }
    }

    #[test]
    fn rgb10_conversion_query_preserves_matrix_and_nominal_range() {
        for (matrix, nominal, expected) in [
            (1, 1, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709),
            (1, 2, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709),
            (2, 1, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601),
            (2, 2, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601),
        ] {
            assert_eq!(
                rgb10_input_color(crate::video_color::processor_color(
                    Some(matrix),
                    Some(nominal)
                )),
                expected
            );
        }
    }

    #[test]
    fn processor_accepts_decoder_ayuv_surfaces_without_a_repacking_step() {
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: 1920,
            Height: 1088,
            MipLevels: 1,
            ArraySize: 4,
            ..Default::default()
        };
        for format in [
            DXGI_FORMAT_AYUV,
            DXGI_FORMAT_Y410,
            DXGI_FORMAT_NV12,
            DXGI_FORMAT_P010,
        ] {
            desc.Format = format;
            assert!(validate_processor_texture(&desc, 3, (1920, 1080)).is_ok());
        }
        desc.Format = DXGI_FORMAT_AYUV;
        assert!(validate_processor_texture(&desc, 4, (1920, 1080)).is_err());
        assert!(validate_processor_texture(&desc, 0, (1921, 1080)).is_err());
        desc.MipLevels = 2;
        assert!(validate_processor_texture(&desc, 0, (1920, 1080)).is_err());
        desc.MipLevels = 1;
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        assert!(validate_processor_texture(&desc, 0, (1920, 1080)).is_err());
    }

    #[test]
    fn busy_or_occluded_presentation_is_not_a_decoder_failure() {
        assert_eq!(
            presentation_status(windows::core::HRESULT(0)).unwrap(),
            Presentation::Presented
        );
        assert_eq!(
            presentation_status(DXGI_ERROR_WAS_STILL_DRAWING).unwrap(),
            Presentation::Busy
        );
        assert_eq!(
            presentation_status(windows::Win32::Foundation::DXGI_STATUS_OCCLUDED).unwrap(),
            Presentation::NotVisible
        );
        let error = presentation_status(DXGI_ERROR_DEVICE_REMOVED).unwrap_err();
        assert_eq!(error.stage, "video-present");
        assert!(error.hresult.is_some());
    }
}
