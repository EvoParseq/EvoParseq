//! Bounded compressed-video queue; decoder resources belong to one worker.
use serde::Serialize;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

// Allow bounded headroom while Media Foundation initializes its first device.
pub const MAX_FRAMES: usize = 32;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ENCODED_MESSAGE: usize = 1024 * 1024;
// Replenish after a quiet interval with native decoder progress, never just
// because wall-clock time passed while a decoder was stalled or idle.
// Windows counts decoded output; Linux counts successful picture submissions;
// Android supplies successfully rendered MediaCodec output releases.
const RECOVERY_HEALTH_INTERVAL: Duration = Duration::from_secs(30);
const RECOVERY_HEALTH_FRAMES: u64 = 30;

/// Direct encoded-video delivery boundary for Linux native frontends and
/// host-side transport tests. The transport must not depend on a UI toolkit.
#[cfg(target_os = "linux")]
pub trait NativeSink: Send + Sync {
    fn submit(&self, bytes: &[u8], info: crate::video_stream::PacketInfo) -> bool;
    fn stop(&self);
}

/// Describe original YUV surfaces without inferring compositor/scanout behavior.
pub fn original_surface_status(ten_bit: bool) -> &'static str {
    if ten_bit {
        "Original P010 surfaces; no app conversion pass. Scanout and final output depth not verified."
    } else {
        "Original NV12 surfaces; no app conversion pass. Scanout not verified."
    }
}

/// Preserve optional effect/device state only for known non-driver resets.
/// A genuine decoder error must retain the original full recreation path.
pub fn can_preserve_effect(reason: Option<&str>) -> bool {
    matches!(
        reason,
        None | Some("optional_video_setup_backlog" | "compressed_queue_full")
    )
}

/// Caller-side deadline, not cancellation of a native driver operation.
#[derive(Clone, Copy)]
pub enum NativeOperation {
    Setup,
    Feed,
    Present,
    Release,
}
impl NativeOperation {
    fn timeout(self) -> Duration {
        Duration::from_secs(if matches!(self, Self::Release) { 2 } else { 10 })
    }
    fn failure(self) -> &'static str {
        match self {
            Self::Setup => "video-native-setup-timeout-restart-required",
            Self::Feed => "video-native-feed-timeout-restart-required",
            Self::Present => "video-native-present-timeout-restart-required",
            Self::Release => "video-native-release-timeout-restart-required",
        }
    }
}

/// CPU wall-clock durations only. No inference about GPU completion/scanout.
#[derive(Clone, Default, Serialize)]
pub struct Timing {
    pub count: u64,
    pub latest_ms: f64,
    pub average_ms: f64,
    pub peak_ms: f64,
    pub total_ns: u128,
}
impl Timing {
    pub fn record(&mut self, elapsed: Duration) {
        let ms = elapsed.as_secs_f64() * 1000.;
        self.count = self.count.saturating_add(1);
        self.latest_ms = ms;
        self.average_ms += (ms - self.average_ms) / self.count as f64;
        self.peak_ms = self.peak_ms.max(ms);
        self.total_ns = self.total_ns.saturating_add(elapsed.as_nanos());
    }
}

#[derive(Clone, Default, Serialize)]
pub struct SampleTime {
    pub count: u64,
    pub latest_ms: f64,
}
impl SampleTime {
    pub fn record(&mut self, elapsed: Duration) {
        self.count = self.count.saturating_add(1);
        self.latest_ms = elapsed.as_secs_f64() * 1000.;
    }
}
#[derive(Clone, Default, Serialize)]
pub struct LocalTiming {
    pub vpl_submit: SampleTime,
    pub vpl_sync: SampleTime,
    pub audio_wait: SampleTime,
    pub decoder_setup: Timing,
    pub compressed_wait: Timing,
    pub decoder_service: Timing,
    pub decoder_residence: Timing,
    pub surface_dispatch: Timing,
    pub presentation_prepare: Timing,
    /// Host-side waits, not GPU execution time. Display wait can overlap audio.
    pub display_event_wait: SampleTime,
    pub decoder_slot_wait: SampleTime,
    pub swapchain_acquire: SampleTime,
    pub swapchain_acquire_peak_ms: f64,
    pub present_call: Timing,
    /// Interval between accepted Present calls; not GPU/scanout timing.
    pub present_interval: Timing,
    /// Time spent servicing decoded output inside the decoder feed callback.
    pub output_service_ns: u128,
}

impl LocalTiming {
    /// Stable presentation order, shared by sampled diagnostics and its view.
    /// Constructed only by telemetry consumers, never by the decoder callback.
    pub fn stages(&self) -> [(&'static str, &Timing); 8] {
        [
            ("Decoder/device setup", &self.decoder_setup),
            ("Compressed queue wait", &self.compressed_wait),
            ("Decoder API service", &self.decoder_service),
            ("Decoder input to output", &self.decoder_residence),
            ("Decoded surface handoff", &self.surface_dispatch),
            ("Presentation preparation", &self.presentation_prepare),
            ("Present API call", &self.present_call),
            ("Present submission interval", &self.present_interval),
        ]
    }
}

#[derive(Clone, Copy)]
struct PendingInput {
    sequence: usize,
    timestamp: i64,
    at: Instant,
}
/// Correlate native decoder outputs without retaining compressed bytes/surfaces.
/// Missing/evicted/ambiguous timestamps remain unknown, never FIFO guesses.
pub struct InFlight {
    slots: [Option<PendingInput>; 64],
    next: usize,
}
impl Default for InFlight {
    fn default() -> Self {
        Self {
            slots: [None; 64],
            next: 0,
        }
    }
}
impl InFlight {
    pub fn begin(&mut self, timestamp: i64) {
        self.slots[self.next % 64] = Some(PendingInput {
            sequence: self.next,
            timestamp,
            at: Instant::now(),
        });
        self.next = self.next.wrapping_add(1);
    }
    pub fn ready(
        &mut self,
        sequence: Option<usize>,
        timestamp: Option<i64>,
        now: Instant,
    ) -> Option<Duration> {
        if let Some(sequence) = sequence {
            let slot = &mut self.slots[sequence % 64];
            if slot.is_some_and(|p| p.sequence == sequence) {
                return now.checked_duration_since(slot.take()?.at);
            }
            return None;
        }
        let mut found = None;
        for (index, value) in self.slots.iter().enumerate() {
            if value.is_some_and(|p| timestamp.is_some_and(|t| p.timestamp == t)) {
                if found.is_some() {
                    return None;
                }
                found = Some(index);
            }
        }
        let input = self.slots[found?].take()?;
        now.checked_duration_since(input.at)
    }
}

/// Baseline fixed policy: only omit obsolete display updates when at least
/// two later pictures are due for display. Never wait for input
/// or discard references. The adaptive policy can tighten this after a late
/// backlog episode; both policies use the existing bounded queue and worker.
pub fn skip_display_for_backlog(queued: usize) -> bool {
    queued >= 2
}

/// Shared display policy; selecting it never changes transport or decoder input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayCatchUpPolicy {
    #[default]
    Fixed,
    Adaptive,
}

// A bounded history of one continuous late-backlog episode, not a frame queue.
// A short burst uses the existing two-update tail. Only persistent, already-late
// input may reduce that tail to one; nothing is held waiting for this interval.
const CATCH_UP_HISTORY: Duration = Duration::from_millis(100);
const CATCH_UP_LATE_WAIT: Duration = Duration::from_millis(8);
#[derive(Default)]
struct DisplayCatchUp {
    policy: DisplayCatchUpPolicy,
    late_since: Option<Instant>,
    last_late: Option<Instant>,
    observations: u8,
    aggressive: bool,
}
impl DisplayCatchUp {
    fn reset(&mut self) {
        self.late_since = None;
        self.last_late = None;
        self.observations = 0;
        self.aggressive = false;
    }
    /// One observation per dequeued input, sharing its existing timing sample.
    /// Return true only when a late episode first enters stricter catch-up.
    fn observe(&mut self, queued: usize, waited: Duration, now: Instant) -> bool {
        if self.policy == DisplayCatchUpPolicy::Fixed {
            return false;
        }
        if queued == 0 || waited < CATCH_UP_LATE_WAIT {
            self.reset();
            return false;
        }
        if self
            .last_late
            .is_some_and(|last| now.saturating_duration_since(last) > CATCH_UP_HISTORY)
        {
            self.reset();
        }
        self.last_late = Some(now);
        let since = *self.late_since.get_or_insert(now);
        self.observations = self.observations.saturating_add(1);
        let previous = self.aggressive;
        self.aggressive =
            self.observations >= 3 && now.saturating_duration_since(since) >= CATCH_UP_HISTORY;
        self.aggressive && !previous
    }
}

#[derive(Clone, Default, Serialize)]
pub struct ComputeSkips {
    pub deferred_replaced: u64,
    pub present_replaced: u64,
    pub backlog: u64,
    pub busy_successor: u64,
    pub conversion_error: u64,
}

/// Presentation policy for this output. No backend here proves panel activation.
#[cfg(evoparseq_product)]
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Vrr {
    #[default]
    Off,
    Dxgi,
    Unavailable,
    SystemManaged,
    CompositorManaged,
}

#[cfg(evoparseq_product)]
impl Vrr {
    pub fn windows(requested: bool, original: bool, tearing: bool) -> Self {
        match (requested, original, tearing) {
            (false, _, _) => Self::Off,
            (true, true, _) => Self::SystemManaged,
            (true, false, true) => Self::Dxgi,
            (true, false, false) => Self::Unavailable,
        }
    }

    pub fn wayland(requested: bool) -> Self {
        if requested {
            Self::CompositorManaged
        } else {
            Self::Off
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Dxgi => "Enabled · unverified",
            Self::Unavailable => "Unavailable",
            Self::SystemManaged => "System managed",
            Self::CompositorManaged => "Compositor managed",
        }
    }
}

/// Exact nearest ranks for 120 successful submission intervals. Only the
/// largest seven durations are needed (ranks 114 and 119 in ascending order).
#[cfg(evoparseq_product)]
#[derive(Clone, Default)]
pub struct SubmissionTail {
    largest: [u32; 7],
    count: u8,
    pub last_us: Option<[u32; 2]>,
}

#[cfg(evoparseq_product)]
impl SubmissionTail {
    fn record(&mut self, interval: Duration) {
        let us = interval.as_micros().min(u32::MAX as u128) as u32;
        if us > self.largest[0] {
            self.largest[0] = us;
            self.largest.sort_unstable();
        }
        self.count += 1;
        if self.count == 120 {
            self.last_us = Some([self.largest[0], self.largest[5]]);
            self.largest.fill(0);
            self.count = 0;
        }
    }
}

#[cfg(evoparseq_product)]
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
pub struct RtxReport {
    pub quality: u8,
    pub state: &'static str,
    pub source: [u32; 2],
    pub target: [u32; 2],
    pub evaluated: u64,
    pub samples: u32,
    pub gpu_us_p50_p95_p99: Option<[u32; 3]>,
}

#[derive(Clone, Default, Serialize)]
pub struct Snapshot {
    #[cfg(evoparseq_product)]
    pub rtx: Option<RtxReport>,
    #[cfg(evoparseq_product)]
    pub vrr: Vrr,
    #[cfg(evoparseq_product)]
    #[serde(skip)]
    pub submission_tail: SubmissionTail,
    #[cfg(all(windows, evoparseq_product))]
    #[serde(skip)]
    pub last_direct_submit: Option<Instant>,
    pub compute_skips: ComputeSkips,
    pub post_cabac_presents: u64,
    pub present_gaps_25ms: u64,
    pub gaps_during_refresh: u64,
    #[serde(skip)]
    pub last_av1_arrival: Option<Instant>,
    pub av1_arrival_gaps: u64,
    pub av1_gap_sample: Option<GapSample>,
    pub local_timing: LocalTiming,
    pub presentation_mode: Option<&'static str>,
    pub display_updates_skipped: u64,
    pub adaptive_display_catch_up: bool,
    pub adaptive_display_catch_up_activations: u64,
    pub decoded_bit_depth: Option<u8>,
    pub decoded_chroma: Option<&'static str>,
    /// RGB swap-chain precision, not the monitor/link's physical bit depth.
    pub display_rgb_bit_depth: Option<u8>,
    pub display_output_fallback: Option<String>,
    pub vsr_status: Option<&'static str>,
    pub recovery_reason: Option<&'static str>,
    pub codec: Option<crate::video_stream::Codec>,
    pub enabled: bool,
    pub decoder_initialized: bool,
    pub low_latency_request_accepted: bool,
    pub mmcss_registered: bool,
    pub decoder: Option<&'static str>,
    pub decoder_fallback: Option<String>,
    pub zero_copy_status: Option<String>,
    pub renderer: Option<&'static str>,
    pub adapter: Option<String>,
    pub gpu_surface_output: bool,
    pub synthetic_pixel_variation_verified: bool,
    pub hardware_decode: Option<bool>,
    /// Observed on the latest decoded output, not a capability/configuration flag.
    pub d3d11_decoder_surface: Option<bool>,
    /// Platform decoder surface reported by its native backend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_decoder_surface: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_graphics_wait: Option<Timing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_decode_wait: Option<Timing>,
    pub frames_queued: u64,
    pub frames_dropped: u64,
    pub frames_submitted: u64,
    /// Original compressed access-unit bytes accepted by the decoder. Excludes
    /// transport headers, FEC and retransmissions; not a target encoder bitrate.
    pub decoder_input_bytes: Option<u64>,
    pub throughput: Option<Throughput>,
    pub frames_decoded: u64,
    pub frames_presented: u64,
    pub input_views_created: u64,
    pub output_views_created: u64,
    pub auto_processing_disabled: bool,
    pub presentations_busy: u64,
    pub presentations_not_visible: u64,
    pub present_max_us: u64,
    pub decode_feed_max_us: u64,
    pub queue_peak_depth: usize,
    pub queue_depth: usize,
    pub queue_bytes: usize,
    pub waiting_for_idr: bool,
    pub recovering: bool,
    pub color_matrix: Option<u32>,
    pub nominal_range: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub failure_stage: Option<&'static str>,
    pub failure_hresult: Option<String>,
    pub worker_finished: bool,
    pub resources_released: bool,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Throughput {
    pub decoded_fps: f64,
    pub presentation_fps: f64,
    pub decoder_input_mbps: Option<f64>,
}
#[derive(Clone, Serialize)]
pub struct GapSample {
    pub interval_us: u64,
    pub since_arrival_us: u64,
    pub queued: usize,
    pub busy_total: u64,
    pub skipped_total: u64,
    pub audio_wait_total: u64,
}
impl Snapshot {
    #[cfg(evoparseq_product)]
    pub fn reject_dxgi_tearing(&mut self) {
        if self.vrr == Vrr::Dxgi {
            self.vrr = Vrr::Unavailable;
            // Do not mix samples from two different presentation policies.
            self.submission_tail = SubmissionTail::default();
        }
    }

    pub fn record_present_gap(&mut self, interval: Duration, refreshing: bool) {
        #[cfg(evoparseq_product)]
        if self.vrr != Vrr::Off {
            self.submission_tail.record(interval);
        }
        self.local_timing.present_interval.record(interval);
        if interval >= Duration::from_millis(25) {
            self.present_gaps_25ms += 1;
            self.gaps_during_refresh += u64::from(refreshing);
        }
    }
    #[cfg(any(windows, test))]
    pub fn record_av1_gap(&mut self, now: Instant, interval: Duration) {
        if let Some(at) = self.last_av1_arrival {
            self.av1_gap_sample = Some(GapSample {
                interval_us: interval.as_micros() as u64,
                since_arrival_us: now.saturating_duration_since(at).as_micros() as u64,
                queued: self.queue_depth,
                busy_total: self.presentations_busy,
                skipped_total: self.display_updates_skipped,
                audio_wait_total: self.local_timing.audio_wait.count,
            });
        }
    }
    pub fn record_decoder_input(&mut self, bytes: usize) {
        self.frames_submitted = self.frames_submitted.saturating_add(1);
        self.decoder_input_bytes = Some(
            self.decoder_input_bytes
                .unwrap_or(0)
                .saturating_add(bytes as u64),
        );
    }
    pub fn hardware_decode_status(&self) -> &'static str {
        match (self.hardware_decode, self.d3d11_decoder_surface) {
            (Some(true), _) => "Yes",
            (Some(false), _) => "No",
            (None, Some(true)) => "Likely (D3D11 decoder surface)",
            _ => "Not reported",
        }
    }
}
#[cfg(evoparseq_product)]
#[test]
fn rejected_tearing_only_changes_the_dxgi_path() {
    for (before, after) in [
        (Vrr::Off, Vrr::Off),
        (Vrr::Dxgi, Vrr::Unavailable),
        (Vrr::Unavailable, Vrr::Unavailable),
        (Vrr::SystemManaged, Vrr::SystemManaged),
        (Vrr::CompositorManaged, Vrr::CompositorManaged),
    ] {
        let mut s = Snapshot {
            vrr: before,
            ..Default::default()
        };
        s.record_present_gap(Duration::from_millis(12), false);
        let count = s.submission_tail.count;
        s.reject_dxgi_tearing();
        assert_eq!(s.vrr, after);
        assert_eq!(
            s.submission_tail.count,
            if before == Vrr::Dxgi { 0 } else { count }
        );
    }
}

#[cfg(evoparseq_product)]
#[test]
fn vrr_reports_only_the_actual_submission_path() {
    for original in [true, false] {
        for tearing in [true, false] {
            assert_eq!(Vrr::windows(false, original, tearing).label(), "Off");
        }
        assert_eq!(Vrr::windows(true, true, original).label(), "System managed");
    }
    assert_eq!(
        Vrr::windows(true, false, true).label(),
        "Enabled · unverified"
    );
    assert_eq!(Vrr::windows(true, false, false).label(), "Unavailable");
    assert_eq!(Vrr::wayland(false), Vrr::Off);
    assert_eq!(Vrr::wayland(true).label(), "Compositor managed");
}

#[cfg(evoparseq_product)]
#[test]
fn submission_percentiles_are_per_output_and_per_window() {
    let mut a = Snapshot::default();
    let mut b = Snapshot {
        vrr: Vrr::CompositorManaged,
        ..Default::default()
    };
    for i in 1..=120 {
        a.record_present_gap(Duration::from_secs(1), false);
        b.record_present_gap(Duration::from_micros(i * 100), false);
    }
    assert_eq!(a.submission_tail.count, 0);
    assert_eq!(b.submission_tail.last_us, Some([11400, 11900]));
    for _ in 0..119 {
        b.record_present_gap(Duration::from_millis(16), false);
    }
    assert_eq!(b.submission_tail.last_us, Some([11400, 11900]));
    b.record_present_gap(Duration::from_millis(90), false);
    assert_eq!(b.submission_tail.last_us, Some([16000; 2]));
    assert_eq!(b.present_gaps_25ms, 1);
}

pub struct Frame {
    /// Optional local playout target. Existing transports leave this unset.
    pub present_at: Option<Instant>,
    pub picture: bool,
    /// Clockwise display quarter-turns, carried with compressed-frame identity.
    pub rotation: u8,
    pub queued_at: Instant,
    pub codec: crate::video_stream::Codec,
    pub bytes: Vec<u8>,
    pub idr: bool,
    pub parameters: bool,
    pub timestamp_100ns: i64,
}

pub struct Queue {
    pub mf_420_fallback: bool,
    pub(crate) compute_playout: bool,
    submission_lead_us: u32,
    previous_schedule: Option<(Instant, Instant)>,
    native_call: Option<(NativeOperation, Instant)>,
    pub native_stalled: bool,
    display_catch_up: DisplayCatchUp,
    pub report: Snapshot,
    pub stopped: bool,
    frames: VecDeque<Frame>,
    free_buffers: Vec<Vec<u8>>,
    free_bytes: usize,
    pub reset_generation: u64,
    pub stream_generation: u64,
    recovery_started: Option<Instant>,
    recovery_attempts: u8,
    drop_newest_on_overflow: bool,
    overflow_drops: u64,
    recovery_healthy_since: Option<(Instant, u64)>,
    pub av1_deferred_refresh: bool,
    optional_setup: bool,
    request_pending: bool,
    last_request: Option<Instant>,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            mf_420_fallback: false,
            compute_playout: false,
            submission_lead_us: 2000,
            previous_schedule: None,
            native_call: None,
            native_stalled: false,
            display_catch_up: Default::default(),
            report: Snapshot {
                waiting_for_idr: true,
                ..Default::default()
            },
            stopped: false,
            frames: VecDeque::new(),
            free_buffers: Vec::new(),
            free_bytes: 0,
            reset_generation: 0,
            stream_generation: 0,
            recovery_started: None,
            recovery_attempts: 0,
            drop_newest_on_overflow: false,
            overflow_drops: 0,
            recovery_healthy_since: None,
            av1_deferred_refresh: false,
            optional_setup: false,
            request_pending: false,
            last_request: None,
        }
    }
}

impl Queue {
    /// Explicitly retain queued compressed work and drop an incoming picture on overflow.
    pub fn use_drop_newest_policy(&mut self) {
        self.drop_newest_on_overflow = true;
    }

    /// Called after input validation, before allocating/copying an incoming
    /// picture when an adapter already knows its size.
    pub fn discard_queue_overflow(&mut self, incoming_bytes: usize) -> bool {
        if !self.drop_newest_on_overflow
            || (self.frames.len() < MAX_FRAMES
                && self.report.queue_bytes.saturating_add(incoming_bytes) <= MAX_BYTES)
        {
            return false;
        }
        self.overflow_drops = self.overflow_drops.saturating_add(1);
        self.report.frames_dropped = self.report.frames_dropped.saturating_add(1);
        if self.overflow_drops.is_power_of_two() {
            crate::event_log::record(
                "WARN",
                "video_queue_overflow_drop",
                serde_json::json!({"reason":"compressed_queue_full_drop_newest",
                    "overflow_drops":self.overflow_drops,
                    "queue_depth":self.report.queue_depth,"queue_bytes":self.report.queue_bytes}),
            );
        }
        true
    }

    pub fn begin_native_call(&mut self, operation: NativeOperation, now: Instant) {
        self.check_native_call(now);
        if !self.native_stalled {
            self.native_call = Some((operation, now));
        }
    }

    pub fn finish_native_call(&mut self, now: Instant) {
        self.check_native_call(now);
        self.native_call = None;
    }

    pub fn check_native_call(&mut self, now: Instant) {
        if !self.native_stalled {
            if let Some((operation, began)) = self.native_call {
                if now.saturating_duration_since(began) >= operation.timeout() {
                    self.native_stalled = true;
                    self.stopped = true;
                    self.fail(operation.failure(), None);
                }
            }
        }
    }

    pub fn with_display_policy(policy: DisplayCatchUpPolicy) -> Self {
        let mut queue = Self::default();
        queue.display_catch_up.policy = policy;
        queue.report.adaptive_display_catch_up = policy == DisplayCatchUpPolicy::Adaptive;
        queue
    }

    /// Read-only at every output/retry point. History advances only in pop().
    pub fn should_skip_display(&self) -> bool {
        let now = Instant::now();
        // Only a due picture can supersede visible output. The decoder
        // still consumes parameter-only packets and respects FIFO order.
        let mut pictures = 0;
        for frame in &self.frames {
            if frame.present_at.is_some_and(|at| at > now) {
                break;
            }
            if frame.picture {
                pictures += 1;
                if skip_display_for_backlog(pictures) {
                    return true;
                }
            }
        }
        self.display_catch_up.aggressive && self.compute_display_backlog(now)
    }
    // Vulkan fence residence includes the time until the next fence poll.
    // Learn the submission lead only from normal picture API service, excluding
    // slot waits, random access, setup and compositor backpressure.
    #[cfg(any(target_os = "linux", test))]
    pub fn observe_submission(&mut self, elapsed: Duration) {
        let target = (elapsed.as_micros().min(4000) as u32 + 1000).max(2000);
        self.submission_lead_us = (self.submission_lead_us * 3 + target).div_ceil(4);
    }
    /// Only a due picture can supersede output. A decode deadline can be
    /// earlier than presentation, and a parameter set has no display output.
    pub(crate) fn compute_display_backlog(&self, now: Instant) -> bool {
        self.frames
            .front()
            .is_some_and(|next| next.picture && next.present_at.is_none_or(|at| at <= now))
    }
    // Only the Windows native adapter opts into this policy. Use the
    // existing enqueue timestamp, never a new wake or a decoded-frame queue.
    #[cfg(any(windows, test))]
    pub fn schedule_av1(&mut self, target: Option<Instant>) {
        if let Some(frame) = self.frames.back_mut().filter(|f| f.picture) {
            if let Some(previous) = self.report.last_av1_arrival.replace(frame.queued_at) {
                if frame.queued_at.saturating_duration_since(previous) >= Duration::from_millis(25)
                {
                    self.report.av1_arrival_gaps += 1;
                }
            }
        }
        self.schedule_native(target);
    }

    #[cfg(any(windows, test))]
    pub fn schedule_native(&mut self, target: Option<Instant>) {
        if let Some(frame) = self.frames.back_mut().filter(|f| f.picture) {
            // Let the first random access picture initialize immediately.
            // For steady state keep the actual audio target when close.
            // Limit the scheduled offset to half a 60 Hz interval, including
            // decode lead. Re-evaluating a wake cannot move this cutoff.
            if frame.idr && self.report.frames_presented == 0 {
                frame.present_at = None;
            } else {
                frame.present_at =
                    target.map(|at| at.min(frame.queued_at + Duration::from_millis(8)));
            }
            return;
        }
        self.schedule_last(target);
    }

    pub fn schedule_last(&mut self, present_at: Option<Instant>) {
        if let Some(frame) = self.frames.back_mut() {
            frame.present_at = present_at;
        }
    }
    #[cfg(any(target_os = "linux", test))]
    pub fn decode_wait(&self, now: Instant) -> Option<Duration> {
        self.decode_wait_for_display(now, false)
    }

    // Compare successive local times only. Regularly spaced A/V targets
    // delivered in a clump (or across a gap) need less pre-decode hold.
    // Ignore low frame rates, clock jumps and missing audio targets.
    fn irregular_arrival(&self, front: &Frame, target: Instant) -> bool {
        let Some((arrival, previous)) = self.previous_schedule else {
            return false;
        };
        let Some(gap) = front.queued_at.checked_duration_since(arrival) else {
            return false;
        };
        let spacing = target.saturating_duration_since(previous);
        (Duration::from_millis(8)..=Duration::from_millis(20)).contains(&spacing)
            && (gap <= Duration::from_millis(4)
                || (Duration::from_millis(25)..=Duration::from_millis(100)).contains(&gap))
    }

    pub(crate) fn decode_wait_for_display(&self, now: Instant, pending: bool) -> Option<Duration> {
        let mut start = self.submission_time(now, pending)?;
        let front = self.frames.front()?;
        if !self.compute_playout && front.picture && !front.idr && start > now {
            let deadline = front.present_at?;
            // Only the native, bounded A/V target. Preserve long holds
            // from other playout policies and the original display time.
            if deadline <= front.queued_at + Duration::from_millis(8)
                && self.irregular_arrival(front, deadline)
            {
                start = start.min(front.queued_at + Duration::from_millis(4));
            }
        }
        start.checked_duration_since(now)
    }

    fn submission_time(&self, now: Instant, pending: bool) -> Option<Instant> {
        let front = self.frames.front()?;
        let deadline = front.present_at?;
        // A second picture already due must not sit behind a future
        // audio anchor after a clock adjustment. Keep reference order.
        if front.picture
            && self
                .frames
                .get(1)
                .is_some_and(|next| next.picture && next.present_at.is_some_and(|at| at <= now))
        {
            return None;
        }
        // Start decoding shortly before the audio-queue target. This reuses the
        // existing compressed queue and wakeup, without holding decoded frames.
        let measured = &self.report.local_timing.decoder_residence;
        // EvoHEVC submits asynchronously, so decoder_residence does not
        // include reconstruction. Use the existing 10 ms maximum lead
        // for its CABAC, GPU work and conversion without waiting on the GPU.
        let lead = if measured.count > 0 {
            measured.average_ms.clamp(0., 9.) + 1.
        } else if self.compute_playout {
            // Give DXGI up to 3 ms more to signal before rotating a pending
            // reference. Keep 7 ms of reconstruction lead and never extend
            // a late, unscheduled, random-access or catch-up decode.
            // Audio scheduling can leave two well-spaced future pictures
            // queued. The second is not a backlog unless its own decode
            // window overlaps this target.
            if pending
                && front.picture
                && !front.idr
                && (self.frames.len() == 1
                    || (self.frames.len() == 2
                        && self.frames[1].picture
                        && !self.frames[1].idr
                        && self.frames[1].present_at.is_some_and(|next| {
                            next.saturating_duration_since(deadline) >= Duration::from_millis(12)
                        })))
            {
                7.
            } else {
                10.
            }
        } else {
            f64::from(self.submission_lead_us) / 1000.
        };
        let lead = Duration::from_secs_f64(lead / 1000.);
        // Two native pictures bunched closer than one decode lead would
        // compete for the same slot. Advance only the first by the overlap
        // (at most 2 ms), without changing either presentation timestamp.
        let overlap = if front.picture && !self.compute_playout {
            self.frames
                .get(1)
                .filter(|next| next.picture)
                .and_then(|next| next.present_at)
                .map_or(Duration::ZERO, |at| {
                    lead.saturating_sub(at.saturating_duration_since(deadline))
                        .min(Duration::from_millis(2))
                })
        } else {
            Duration::ZERO
        };
        deadline.checked_sub(lead + overlap)
    }

    #[cfg(test)]
    pub fn submit(
        &mut self,
        bytes: &[u8],
        idr: bool,
        parameters: bool,
        timestamp_100ns: i64,
    ) -> bool {
        let accepted = self.submit_codec(
            bytes.to_vec(),
            idr,
            parameters,
            timestamp_100ns,
            crate::video_stream::Codec::H264,
        );
        if accepted {
            self.set_last_packet(0, idr || !parameters);
        }
        accepted
    }

    pub fn submit_codec(
        &mut self,
        bytes: Vec<u8>,
        idr: bool,
        parameters: bool,
        timestamp_100ns: i64,
        codec: crate::video_stream::Codec,
    ) -> bool {
        self.submit_codec_limit(
            bytes,
            idr,
            parameters,
            timestamp_100ns,
            codec,
            MAX_ENCODED_MESSAGE,
        )
    }

    /// Native encoded video has its own bounded byte budget; this does not
    /// increase control/SCTP message limits or the total compressed queue size.
    #[cfg(target_os = "linux")]
    pub fn submit_native_codec(
        &mut self,
        bytes: Vec<u8>,
        idr: bool,
        parameters: bool,
        timestamp_100ns: i64,
        codec: crate::video_stream::Codec,
    ) -> bool {
        self.submit_codec_limit(bytes, idr, parameters, timestamp_100ns, codec, MAX_BYTES)
    }

    fn submit_codec_limit(
        &mut self,
        bytes: Vec<u8>,
        idr: bool,
        parameters: bool,
        timestamp_100ns: i64,
        codec: crate::video_stream::Codec,
        limit: usize,
    ) -> bool {
        if self.report.codec.is_some_and(|previous| previous != codec) {
            self.fail("video-unexpected-codec-change", None);
            return false;
        }
        if self.stopped
            || self.report.failure_stage.is_some()
            || (self.report.waiting_for_idr && !idr && !parameters)
        {
            self.report.frames_dropped = self.report.frames_dropped.saturating_add(1);
            self.recycle(bytes);
            return false;
        }
        if bytes.len() > limit {
            self.fail("video-input-too-large", None);
            self.report.frames_dropped += 1;
            return false;
        }
        // While optional GPU initialization owns the video worker, the first
        // full queue already invalidated the reference chain. Do not accept
        // another burst (or another IDR) until initialization finishes and a
        // fresh keyframe can be requested. Otherwise each 32-frame burst
        // triggers another recovery, without any chance to decode it.
        if self.optional_setup
            && self.report.recovery_reason == Some("optional_video_setup_backlog")
        {
            self.report.frames_dropped = self.report.frames_dropped.saturating_add(1);
            self.recycle(bytes);
            return false;
        }
        // When selected, the drop-newest policy retains queued work and drops the incoming
        // picture. Queue pressure alone must not restart the host stream,
        // recreate the decoder or exhaust a decoder-error budget.
        if self.discard_queue_overflow(bytes.len()) {
            self.recycle(bytes);
            return false;
        }
        if self.frames.len() >= MAX_FRAMES
            || self.report.queue_bytes.saturating_add(bytes.len()) > MAX_BYTES
        {
            // Recovery remains the default unless drop-newest was explicitly selected.
            self.recover_for(Instant::now(), "compressed_queue_full");
            self.report.frames_dropped = self.report.frames_dropped.saturating_add(1);
            return false;
        }
        if idr {
            // A LOWLAT rebuild already supplied the requested key. Keep the
            // existing WebRTC recovery/request policy (stream_generation=0).
            if self.stream_generation != 0 {
                self.request_pending = false;
            }
            self.report.waiting_for_idr = false;
        }
        self.report.frames_queued = self.report.frames_queued.saturating_add(1);
        self.report.codec = Some(codec);
        self.report.queue_bytes += bytes.len();
        self.frames.push_back(Frame {
            present_at: None,
            picture: false,
            rotation: 0,
            queued_at: Instant::now(),
            codec,
            bytes,
            idr,
            parameters,
            timestamp_100ns,
        });
        self.report.queue_depth = self.frames.len();
        self.report.queue_peak_depth = self.report.queue_peak_depth.max(self.frames.len());
        true
    }

    pub fn set_last_packet(&mut self, rotation: u8, picture: bool) {
        if let Some(frame) = self.frames.back_mut() {
            frame.rotation = rotation;
            frame.picture = picture;
        }
    }

    pub fn pop(&mut self) -> Option<Frame> {
        self.pop_for_display(false)
    }

    /// Only an ordinary picture can run between drawing and presentation.
    /// Setup, recovery and stream changes stay on the normal submission path.
    #[cfg(target_os = "linux")]
    pub fn overlap_candidate(&self, generation: u64) -> bool {
        !self.stopped
            && self.reset_generation == generation
            && self.report.failure_stage.is_none()
            && !self.report.waiting_for_idr
            && self
                .frames
                .front()
                .is_some_and(|f| f.picture && !f.idr && !f.parameters)
    }

    /// Use the same timestamp for the wakeup decision and queue accounting.
    #[cfg(any(target_os = "linux", test))]
    pub fn pop_scheduled(
        &mut self,
        now: Instant,
        acquire: Duration,
    ) -> (Option<Frame>, Option<Duration>) {
        // The surface acquire and compositor still have to run after decode.
        // Bound only the audio hold, never move the presentation timestamp
        // used for catch-up. Repeated wakeups cannot renew this budget.
        let wait = self.submission_time(now, false).and_then(|start| {
            let wait = start.checked_duration_since(now)?;
            let frame = self.frames.front()?;
            if !frame.picture || self.frames.len() > 1 {
                return None;
            }
            let cap = if !frame.idr
                && !self.compute_playout
                && self.irregular_arrival(frame, frame.present_at?)
            {
                3
            } else {
                5
            };
            let remaining =
                (frame.queued_at + Duration::from_millis(cap)).checked_duration_since(now)?;
            // Overlap a bounded part of the preceding surface wait with
            // playout slack. A slow compositor must never add a delay.
            Some(
                wait.saturating_sub(acquire.min(Duration::from_millis(4)))
                    .min(remaining),
            )
        });
        if let Some(wait) = wait.filter(|wait| !wait.is_zero()) {
            (None, Some(wait))
        } else {
            (self.pop_at(now), None)
        }
    }

    pub(crate) fn pop_for_display(&mut self, pending: bool) -> Option<Frame> {
        if self.frames.is_empty()
            || self
                .decode_wait_for_display(Instant::now(), pending)
                .is_some()
        {
            return None;
        }
        self.pop_at(Instant::now())
    }

    fn pop_at(&mut self, now: Instant) -> Option<Frame> {
        let frame = self.frames.pop_front()?;
        if self.compute_playout {
            self.previous_schedule = None;
        } else if frame.picture {
            self.previous_schedule = frame.present_at.map(|at| (frame.queued_at, at));
        }
        self.report.queue_bytes -= frame.bytes.len();
        self.report.queue_depth = self.frames.len();
        let waited = now.saturating_duration_since(frame.queued_at);
        self.report.local_timing.compressed_wait.record(waited);
        if self
            .display_catch_up
            .observe(self.frames.len(), waited, now)
        {
            self.report.adaptive_display_catch_up_activations = self
                .report
                .adaptive_display_catch_up_activations
                .saturating_add(1);
        }
        Some(frame)
    }

    pub fn take_buffer(&mut self) -> Vec<u8> {
        let buffer = self.free_buffers.pop().unwrap_or_default();
        self.free_bytes -= buffer.capacity();
        buffer
    }

    pub fn recycle(&mut self, mut buffer: Vec<u8>) {
        if !self.stopped
            && self.report.failure_stage.is_none()
            && self.free_buffers.len() < MAX_FRAMES
            && self.free_bytes.saturating_add(buffer.capacity()) <= MAX_BYTES
        {
            buffer.clear();
            self.free_bytes += buffer.capacity();
            self.free_buffers.push(buffer);
        }
    }

    /// An explicit encoder rebuild starts a new reference chain and may use a
    /// different codec. Retire old compressed work before any new payload is
    /// queued; this is not a decoder failure and consumes no recovery attempt.
    pub fn encoder_rebuilt(&mut self, now: Instant) -> bool {
        if self.stopped || self.report.failure_stage.is_some() {
            return false;
        }
        self.clear();
        self.compute_playout = false;
        self.stream_generation = self.stream_generation.wrapping_add(1);
        self.reset_generation = self.reset_generation.wrapping_add(1);
        self.report.codec = None;
        self.report.waiting_for_idr = true;
        self.begin_format_change(now, true);
        true
    }

    pub fn optional_setup(&mut self, active: bool) {
        self.optional_setup = active;
        if !active && self.report.recovering {
            self.recovery_started = Some(Instant::now());
        }
    }
    pub fn recover(&mut self, now: Instant) -> bool {
        self.recover_for(now, "decoder_recovery")
    }
    pub fn fallback_to_mf_420(&mut self, now: Instant, detail: &str) -> bool {
        if self.mf_420_fallback {
            return true;
        }
        self.mf_420_fallback = true;
        self.report.decoder_fallback = Some(format!(
            "Codec compatibility: requesting 4:2:0 and Media Foundation: {detail}"
        ));
        crate::event_log::record(
            "WARN",
            "video_chroma_fallback_requested",
            serde_json::json!({"reason":"decoder_compatibility","requested_chroma":"4:4:4",
                "fallback_chroma":"4:2:0","fallback_decoder":"Media Foundation"}),
        );
        self.recover_for(now, "codec_compatibility_420_mf")
    }
    fn recover_for(&mut self, now: Instant, reason: &'static str) -> bool {
        if self.stopped || self.report.failure_stage.is_some() {
            return false;
        }
        let warmup = self.optional_setup && reason == "compressed_queue_full";
        let budget_replenished = !warmup
            && self.recovery_healthy_since.is_some_and(|(since, decoded)| {
                now.saturating_duration_since(since) >= RECOVERY_HEALTH_INTERVAL
                    && self.report.frames_decoded.saturating_sub(decoded) >= RECOVERY_HEALTH_FRAMES
            });
        if budget_replenished {
            self.recovery_attempts = 0;
        }
        self.recovery_healthy_since = None;
        if !warmup && self.recovery_attempts >= 3 {
            self.fail("video-recovery-exhausted", None);
            return false;
        }
        if !warmup {
            self.recovery_attempts += 1;
        }
        self.report.recovery_reason = Some(if warmup {
            "optional_video_setup_backlog"
        } else {
            reason
        });
        crate::event_log::record(
            "WARN",
            "video_recovery_requested",
            serde_json::json!({
                "reason":self.report.recovery_reason,"queue_depth":self.report.queue_depth,
                "queue_bytes":self.report.queue_bytes,"attempt":self.recovery_attempts,
                "budget_replenished":budget_replenished,
            }),
        );
        self.reset_generation += 1;
        self.clear();
        self.report.waiting_for_idr = true;
        self.report.decoder_initialized = false;
        self.report.recovering = true;
        self.recovery_started = Some(now);
        self.request_pending = true;
        true
    }

    /// Setup must not gate away deltas following an already queued IDR.
    #[cfg(any(target_os = "android", test))]
    pub fn has_queued_idr(&self) -> bool {
        self.frames.iter().any(|frame| frame.idr)
    }

    /// A valid stream format change is not a decoder failure. Preserve queued
    /// compressed frames, especially an already received random-access picture,
    /// and keep the existing keyframe deadline/rate limit if one is needed.
    pub fn begin_format_change(&mut self, now: Instant, needs_keyframe: bool) {
        self.recovery_healthy_since = None;
        self.report.decoder_initialized = false;
        if needs_keyframe {
            self.report.waiting_for_idr = true;
            self.report.recovering = true;
            self.recovery_started = Some(now);
            self.request_pending = true;
        }
    }

    pub fn check_recovery(&mut self, now: Instant) {
        if !self.optional_setup
            && self
                .recovery_started
                .is_some_and(|start| now.duration_since(start) >= Duration::from_secs(5))
        {
            self.fail("video-recovery-timeout", None);
        }
    }

    pub fn take_keyframe_request(&mut self, now: Instant) -> Option<crate::video_stream::Codec> {
        self.check_recovery(now);
        if self.stopped
            || self.report.failure_stage.is_some()
            || !self.request_pending
            // The decoder cannot service the requested keyframe until the
            // optional setup releases its worker. Ask only after it finishes.
            || (self.optional_setup
                && self.report.recovery_reason == Some("optional_video_setup_backlog"))
            || self
                .last_request
                .is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))
        {
            return None;
        }
        let codec = self.report.codec?;
        self.request_pending = false;
        self.last_request = Some(now);
        Some(codec)
    }

    pub fn recovered(&mut self, now: Instant) {
        if self.report.recovering && !self.optional_setup {
            self.recovery_healthy_since = Some((now, self.report.frames_decoded));
        }
        self.report.recovery_reason = None;
        self.report.waiting_for_idr = false;
        self.recovery_started = None;
        self.request_pending = false;
        self.report.recovering = false;
    }

    pub fn request_failed(&mut self, generation: u64) {
        if !self.stopped && self.report.recovering && self.reset_generation == generation {
            self.fail("video-recovery-request-failed", None);
        }
    }

    pub fn fail(&mut self, stage: &'static str, hresult: Option<String>) {
        if self.report.failure_stage.is_none() {
            crate::event_log::record(
                "ERROR",
                "video_stopped",
                serde_json::json!({"stage":stage,"hresult":hresult}),
            );
            self.report.failure_stage = Some(stage);
            self.report.failure_hresult = hresult;
        }
        self.clear();
        self.request_pending = false;
        self.recovery_started = None;
        self.report.recovering = false;
    }

    pub fn clear(&mut self) {
        self.previous_schedule = None;
        self.av1_deferred_refresh = false;
        self.display_catch_up.reset();
        self.submission_lead_us = 2000;
        self.report.frames_dropped = self
            .report
            .frames_dropped
            .saturating_add(self.frames.len() as u64);
        while let Some(frame) = self.frames.pop_front() {
            self.recycle(frame.bytes);
        }
        if self.stopped || self.report.failure_stage.is_some() {
            self.free_buffers.clear();
            self.free_bytes = 0;
        }
        self.report.queue_depth = 0;
        self.report.queue_bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn native_arrival_jitter_trims_only_the_existing_wait_and_preserves_targets() {
        let base = Instant::now();
        let ms = Duration::from_millis;
        for (gap, spacing, trim) in [
            (16, 16, false),
            (30, 30, false),
            (101, 16, false),
            (4, 16, true),
            (25, 16, true),
            (4, 4, false),
            (25, 0, false),
        ] {
            let mut q = Queue::default();
            let at = base + ms(gap);
            let target = at + ms(8);
            assert!(q.submit(&[1], true, false, 0));
            q.frames[0].queued_at = base;
            q.schedule_last(Some(target - ms(spacing)));
            q.pop_at(base).unwrap();
            assert!(q.submit(&[2], false, false, 1));
            q.frames[0].queued_at = at;
            q.schedule_last(Some(target));
            let expected = ms(if trim { 3 } else { 5 });
            assert_eq!(q.pop_scheduled(at, Duration::ZERO).1, Some(expected));
            assert_eq!(q.pop_scheduled(at, ms(4)).1, Some(ms(2)));
            let hold = ms(if trim { 4 } else { 6 });
            assert_eq!(q.decode_wait(at), Some(hold));
            assert_eq!(q.decode_wait(at + ms(1)), Some(hold - ms(1)));
            assert_eq!(q.decode_wait(at + hold + ms(1)), None);
            assert_eq!(q.pop_at(at + hold).unwrap().present_at, Some(target));
            q.clear();
            assert!(q.previous_schedule.is_none());
        }
    }
    #[test]
    fn av1_first_picture_starts_immediately_then_tracks_audio_and_arrival_gaps() {
        let mut q = Queue::default();
        let now = Instant::now();
        q.report.record_av1_gap(now, Duration::from_millis(28));
        assert!(q.report.av1_gap_sample.is_none());
        for (i, elapsed) in [0, 16, 42].into_iter().enumerate() {
            assert!(q.submit_codec(
                vec![1],
                i == 0,
                i == 0,
                i as i64,
                crate::video_stream::Codec::Av1
            ));
            q.set_last_packet(0, true);
            let at = now + Duration::from_millis(elapsed);
            q.frames.back_mut().unwrap().queued_at = at;
            let target = Some(at + Duration::from_millis(16));
            q.schedule_av1(target);
            assert_eq!(
                q.frames.back().unwrap().present_at,
                if i == 0 {
                    None
                } else {
                    Some(at + Duration::from_millis(8))
                }
            );
            q.report.frames_presented += 1;
        }
        assert_eq!(q.report.av1_arrival_gaps, 1);
        for codec in [
            crate::video_stream::Codec::H264,
            crate::video_stream::Codec::Hevc,
        ] {
            let mut native = Queue::default();
            assert!(native.submit_codec(vec![1], true, true, 0, codec));
            native.set_last_packet(0, true);
            native.frames.front_mut().unwrap().queued_at = now;
            let target = Some(now + Duration::from_millis(24));
            native.schedule_native(target);
            assert_eq!(native.decode_wait(now), None);
            native.report.frames_presented = 1;
            native.schedule_native(target);
            assert_eq!(native.decode_wait(now), Some(Duration::from_millis(6)));
            assert_eq!(native.report.av1_arrival_gaps, 0);
        }
        let mut scheduled = Queue::default();
        scheduled.report.frames_presented = 1;
        assert!(scheduled.submit_codec(vec![1], true, true, 0, crate::video_stream::Codec::Av1));
        scheduled.set_last_packet(0, true);
        scheduled.frames.front_mut().unwrap().queued_at = now;
        scheduled.schedule_av1(Some(now + Duration::from_millis(16)));
        assert_eq!(scheduled.decode_wait(now), Some(Duration::from_millis(6)));
        assert_eq!(scheduled.decode_wait(now + Duration::from_millis(7)), None);
        scheduled.schedule_av1(Some(now + Duration::from_millis(3)));
        assert_eq!(scheduled.decode_wait(now), Some(Duration::from_millis(1)));
        scheduled.schedule_av1(None);
        assert_eq!(scheduled.decode_wait(now), None);
        q.report
            .record_av1_gap(now + Duration::from_millis(49), Duration::from_millis(30));
        let g = q.report.av1_gap_sample.unwrap();
        assert_eq!(
            (g.interval_us, g.since_arrival_us, g.queued),
            (30000, 7000, 3)
        );
    }

    #[test]
    fn native_targets_keep_decoder_lead_and_catch_up_in_order() {
        use crate::video_stream::Codec;
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            let mut q = Queue::default();
            let now = Instant::now();
            for index in 0..2 {
                assert!(q.submit_codec(vec![1], index == 0, index == 0, index, codec));
                q.set_last_packet(0, true);
                q.frames.back_mut().unwrap().queued_at = now;
                q.schedule_last(Some(now + Duration::from_millis(16)));
                assert_eq!(
                    q.frames.back().unwrap().present_at,
                    Some(now + Duration::from_millis(16))
                );
            }
            q.compute_playout = true;
            q.schedule_last(Some(now + Duration::from_millis(16)));
            assert_eq!(
                q.frames.back().unwrap().present_at,
                Some(now + Duration::from_millis(16))
            );
            q.compute_playout = false;
            assert_eq!(q.decode_wait(now), Some(Duration::from_millis(12)));
            q.schedule_last(Some(now + Duration::from_millis(17)));
            assert_eq!(q.decode_wait(now), Some(Duration::from_millis(13)));
            q.schedule_last(Some(now + Duration::from_millis(32)));
            assert_eq!(q.decode_wait(now), Some(Duration::from_millis(14)));
            q.schedule_last(Some(now));
            assert_eq!(q.decode_wait(now), None);
            assert!(q.frames.front().unwrap().idr);
        }
    }

    #[test]
    fn presentation_gaps_sample_refresh_state_only_at_submission() {
        let mut s = Snapshot::default();
        for (ms, active) in [(16, true), (25, false), (31, true)] {
            s.record_present_gap(Duration::from_millis(ms), active);
        }
        assert_eq!((s.present_gaps_25ms, s.gaps_during_refresh), (2, 1));
        assert_eq!(s.local_timing.present_interval.count, 3);
    }
    #[test]
    fn future_successor_preserves_a_display_slot_without_delaying_catch_up() {
        let now = Instant::now();
        let mut q = Queue::default();
        assert!(q.submit(&[1], true, false, 0));
        q.pop().unwrap();
        q.compute_playout = true;
        for i in 1..=2 {
            assert!(q.submit(&[1], false, false, i));
            q.schedule_last(Some(now + Duration::from_millis(16 * i as u64)));
        }
        let wait = |q: &Queue| q.decode_wait_for_display(now, true);
        assert_eq!(wait(&q), Some(Duration::from_millis(9)));
        q.schedule_last(Some(now + Duration::from_millis(22)));
        assert_eq!(wait(&q), q.decode_wait(now));
        q.schedule_last(None);
        assert_eq!(wait(&q), q.decode_wait(now));
        assert!(q
            .decode_wait_for_display(now + Duration::from_millis(17), true)
            .is_none());
    }
    #[test]
    fn compute_lead_keeps_the_target_and_decode_order() {
        let now = Instant::now();
        let mut q = Queue::default();
        for i in 0..2 {
            assert!(q.submit(&[1], i == 0, false, i));
            q.schedule_last(Some(now + Duration::from_millis(32 + 16 * i as u64)));
        }
        assert_eq!(q.decode_wait(now), Some(Duration::from_millis(30)));
        q.compute_playout = true;
        assert_eq!(q.decode_wait(now), Some(Duration::from_millis(22)));
        assert_eq!(q.decode_wait_for_display(now, true), q.decode_wait(now));
        let start = now + Duration::from_millis(23);
        assert!(q.decode_wait(start).is_none());
        assert!(!q.compute_display_backlog(start));
        let frame = q.pop_at(start).unwrap();
        assert!(q.previous_schedule.is_none());
        assert!(frame.idr);
        assert_eq!(frame.present_at, Some(now + Duration::from_millis(32)));
        assert_eq!(q.decode_wait(start), Some(Duration::from_millis(15)));
        assert_eq!(
            q.decode_wait_for_display(start, true),
            Some(Duration::from_millis(18))
        );
        let early = now + Duration::from_millis(39);
        assert!(q.decode_wait(early).is_none());
        assert_eq!(
            q.decode_wait_for_display(early, true),
            Some(Duration::from_millis(2))
        );
        assert!(q
            .decode_wait_for_display(now + Duration::from_millis(42), true)
            .is_none());
        q.compute_playout = false;
        assert_eq!(q.decode_wait(start), Some(Duration::from_millis(23)));
        q.compute_playout = true;
        q.report
            .local_timing
            .decoder_residence
            .record(Duration::from_millis(5));
        assert_eq!(q.decode_wait(start), Some(Duration::from_millis(19)));
        assert!(q.decode_wait(now + Duration::from_millis(44)).is_none());
        q.schedule_last(None);
        assert!(q.decode_wait(start).is_none());
        assert_eq!(q.pop().unwrap().timestamp_100ns, 1);
        assert!(q.encoder_rebuilt(now));
        assert!(!q.compute_playout);
    }
    #[test]
    fn audio_playout_wait_uses_the_existing_queue_and_future_frames_are_not_backlog() {
        use super::*;
        let mut queue = Queue::default();
        let now = Instant::now();
        for i in 0..3 {
            assert!(queue.submit(&[1, 2, 3], i == 0, false, i));
            queue.schedule_last(Some(now + Duration::from_millis(80 + i as u64 * 16)));
        }
        assert!(queue.decode_wait(now).unwrap() >= Duration::from_millis(75));
        assert!(queue.pop().is_none());
        assert!(!queue.should_skip_display());
        assert_eq!(queue.report.queue_depth, 3);
        assert!(queue.decode_wait(now + Duration::from_millis(90)).is_none());
        let frame = queue.pop_at(now + Duration::from_millis(90)).unwrap();
        assert!(frame.idr);
        assert_eq!(frame.timestamp_100ns, 0);
        assert_eq!(frame.bytes, [1, 2, 3]);
        for queued in &mut queue.frames {
            queued.present_at = None;
        }
        assert!(queue.should_skip_display());
        queue.set_last_packet(0, false);
        assert!(!queue.should_skip_display());
        queue.frames.front_mut().unwrap().picture = false;
        assert!(!queue.should_skip_display());
        queue.set_last_packet(0, true);
        assert!(!queue.should_skip_display());
        queue.frames.front_mut().unwrap().picture = true;
        assert!(queue.should_skip_display());
        queue.frames.front_mut().unwrap().present_at =
            Some(Instant::now() + Duration::from_secs(10));
        assert!(!queue.should_skip_display());
        queue.frames.front_mut().unwrap().present_at = None;
        assert_eq!(queue.pop().unwrap().timestamp_100ns, 1);
        assert_eq!(queue.pop().unwrap().timestamp_100ns, 2);
    }
    use super::*;
    #[test]
    fn linux_audio_hold_expires_once_and_never_stalls_a_burst() {
        let mut q = Queue::default();
        assert!(q.submit(&[1], true, false, 0));
        let at = q.frames[0].queued_at;
        let due = at + Duration::from_millis(28);
        q.schedule_last(Some(due));
        for ms in [0, 3] {
            assert_eq!(
                q.pop_scheduled(at + Duration::from_millis(ms), Duration::ZERO)
                    .1,
                Some(Duration::from_millis(5 - ms))
            );
        }
        let frame = q
            .pop_scheduled(at + Duration::from_millis(5), Duration::ZERO)
            .0
            .unwrap();
        assert_eq!(frame.present_at, Some(due));
        for byte in [2, 3] {
            assert!(q.submit(&[byte], false, false, 0));
            q.schedule_last(Some(due));
        }
        assert_eq!(q.pop_scheduled(at, Duration::ZERO).0.unwrap().bytes, [2]);
        q.schedule_last(Some(at + Duration::from_millis(8)));
        assert_eq!(
            q.pop_scheduled(at, Duration::from_secs(1)).1,
            Some(Duration::from_millis(2))
        );
        q.schedule_last(None);
        assert_eq!(q.pop_scheduled(at, Duration::ZERO).0.unwrap().bytes, [3]);
    }

    #[test]
    fn early_decode_is_not_a_display_deadline_and_lead_is_bounded() {
        let mut q = Queue::default();
        let now = Instant::now();
        q.submit(&[1], true, false, 0);
        q.schedule_last(Some(now + Duration::from_millis(6)));
        assert_eq!(q.decode_wait(now), Some(Duration::from_millis(4)));
        for _ in 0..40 {
            q.observe_submission(Duration::from_millis(60));
        }
        assert_eq!(q.decode_wait(now), Some(Duration::from_millis(1)));
        assert!(q.decode_wait(now + Duration::from_millis(2)).is_none());
        assert!(!q.compute_display_backlog(now + Duration::from_millis(2)));
        assert!(q.compute_display_backlog(now + Duration::from_millis(6)));
        q.clear();
        assert_eq!(q.submission_lead_us, 2000);
    }
    #[test]
    fn display_backlog_requires_a_due_picture_and_preserves_references() {
        let now = Instant::now();
        let mut q = Queue::default();
        assert!(!q.compute_display_backlog(now));
        assert!(q.submit(&[7], false, true, 0));
        assert!(q.submit(&[5], true, false, 1));
        let due = now + Duration::from_millis(20);
        q.schedule_last(Some(due));
        assert!(!q.compute_display_backlog(due));
        assert_eq!(q.pop().unwrap().bytes, [7]);
        assert!(!q.compute_display_backlog(now));
        assert!(q.compute_display_backlog(due));
        assert!(q.pop_at(due).unwrap().idr);
        assert!(q.submit(&[6], false, false, 2));
        assert!(q.compute_display_backlog(due));
        assert_eq!(q.pop().unwrap().bytes, [6]);
    }
    #[test]
    fn opening_on_headers_does_not_rearm_ingress_after_a_queued_idr() {
        let mut queue = Queue::default();
        assert!(queue.submit(&[7, 8], false, true, 0));
        assert!(queue.submit(&[5], true, false, 1));
        let header = queue.pop().unwrap();
        let needs_keyframe = !header.idr && !queue.has_queued_idr();
        queue.begin_format_change(Instant::now(), needs_keyframe);
        assert!(queue.submit(&[1], false, false, 2));
        assert_eq!(queue.pop().unwrap().bytes, vec![5]);
        assert_eq!(queue.pop().unwrap().bytes, vec![1]);
        assert!(!queue.has_queued_idr());
    }
    #[test]
    fn chroma_fallback_is_sticky_bounded_and_requires_fresh_random_access() {
        let now = Instant::now();
        let mut q = Queue::default();
        assert!(q.submit(&[1], true, false, 0));
        assert!(q.fallback_to_mf_420(now, "unsupported output format"));
        let generation = q.reset_generation;
        assert!(q.mf_420_fallback && q.report.waiting_for_idr);
        assert_eq!(q.report.queue_depth, 0);
        assert!(q
            .report
            .decoder_fallback
            .as_deref()
            .unwrap()
            .contains("unsupported output format"));
        assert!(q.take_keyframe_request(now).is_some());
        assert!(q.fallback_to_mf_420(now, "repeated old frame"));
        assert_eq!(q.reset_generation, generation);
        assert!(q
            .take_keyframe_request(now + Duration::from_secs(1))
            .is_none());
        q.check_recovery(now + Duration::from_secs(6));
        assert_eq!(q.report.failure_stage, Some("video-recovery-timeout"));
        assert!(!Queue::default().mf_420_fallback);
    }

    #[test]
    fn native_deadlines_cover_only_active_calls_and_never_claim_resource_release() {
        let now = Instant::now();
        for operation in [
            NativeOperation::Setup,
            NativeOperation::Feed,
            NativeOperation::Present,
            NativeOperation::Release,
        ] {
            let mut queue = Queue::default();
            queue.check_native_call(now + Duration::from_secs(3600));
            assert!(
                !queue.native_stalled,
                "an idle stream is not a stuck driver"
            );
            queue.begin_native_call(operation, now);
            queue.check_native_call(now + operation.timeout() - Duration::from_nanos(1));
            assert!(!queue.native_stalled);
            queue.check_native_call(now + operation.timeout());
            assert!(queue.native_stalled && queue.stopped);
            assert_eq!(queue.report.failure_stage, Some(operation.failure()));
            assert!(!queue.report.worker_finished && !queue.report.resources_released);
            queue.finish_native_call(now + operation.timeout() + Duration::from_secs(1));
            queue.begin_native_call(NativeOperation::Feed, now + Duration::from_secs(100));
            assert!(
                queue.native_call.is_none(),
                "late completion must not restart a retired worker"
            );
            assert_eq!(queue.report.failure_stage, Some(operation.failure()));
        }
        let mut healthy = Queue::default();
        healthy.begin_native_call(NativeOperation::Feed, now);
        healthy.finish_native_call(now + Duration::from_millis(1));
        healthy.check_native_call(now + Duration::from_secs(3600));
        assert!(!healthy.native_stalled);
    }

    #[test]
    fn stalled_native_owner_keeps_resource_until_its_call_returns() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc, Mutex,
        };
        struct Resource(Arc<AtomicBool>, std::thread::ThreadId);
        impl Drop for Resource {
            fn drop(&mut self) {
                assert_eq!(self.1, std::thread::current().id());
                self.0.store(true, Ordering::Release);
            }
        }
        let queue = Arc::new(Mutex::new(Queue::default()));
        let released = Arc::new(AtomicBool::new(false));
        let (start, ready) = mpsc::channel();
        let (resume, blocked) = mpsc::channel();
        let q = queue.clone();
        let dropped = released.clone();
        let worker = std::thread::spawn(move || {
            let resource = Resource(dropped, std::thread::current().id());
            let began = Instant::now();
            q.lock()
                .unwrap()
                .begin_native_call(NativeOperation::Feed, began);
            start.send(began).unwrap();
            blocked.recv_timeout(Duration::from_secs(2)).unwrap();
            q.lock().unwrap().finish_native_call(Instant::now());
            drop(resource);
        });
        let began = ready.recv_timeout(Duration::from_secs(2)).unwrap();
        {
            let mut q = queue.lock().unwrap();
            q.check_native_call(began + Duration::from_secs(10));
            assert!(q.native_stalled && q.stopped);
            assert!(!q.report.resources_released);
            // Queue cancellation and compressed-buffer cleanup cannot free an
            // owner-thread resource still inside a native call.
            q.clear();
            assert!(!released.load(Ordering::Acquire));
        }
        resume.send(()).unwrap();
        worker.join().unwrap();
        assert!(released.load(Ordering::Acquire));
        assert!(queue.lock().unwrap().native_stalled);
    }
    #[test]
    fn announced_encoder_rebuild_retires_old_codec_without_spending_error_budget() {
        use crate::video_stream::Codec;
        let mut q = Queue::default();
        for turn in 0..8 {
            let old = if turn % 2 == 0 {
                Codec::Hevc
            } else {
                Codec::H264
            };
            assert!(q.submit_codec(vec![1], true, true, 0, old));
            let previous = q.reset_generation;
            assert!(q.encoder_rebuilt(Instant::now()));
            assert_eq!(q.reset_generation, previous + 1);
            assert_eq!(q.stream_generation, previous + 1);
            assert_eq!(q.report.queue_depth, 0);
            assert_eq!(q.report.codec, None);
            assert_eq!(q.recovery_attempts, 0);
            let next = if old == Codec::Hevc {
                Codec::H264
            } else {
                Codec::Hevc
            };
            let bytes = vec![2];
            let pointer = bytes.as_ptr();
            assert!(q.submit_codec(bytes, true, true, 1, next));
            assert_eq!(q.take_keyframe_request(Instant::now()), None);
            let frame = q.pop().unwrap();
            assert_eq!(frame.codec, next);
            assert_eq!(frame.bytes.as_ptr(), pointer);
            q.recovered(Instant::now());
        }
        q.stopped = true;
        assert!(!q.encoder_rebuilt(Instant::now()));
    }
    #[test]
    fn local_timing_is_bounded_and_measures_queue_age_without_sleeping() {
        let mut q = Queue::default();
        assert!(q.submit(&[1], true, false, 0));
        q.frames.front_mut().unwrap().queued_at = Instant::now() - Duration::from_millis(20);
        q.pop().unwrap();
        assert_eq!(q.report.local_timing.compressed_wait.count, 1);
        assert!(q.report.local_timing.compressed_wait.latest_ms >= 20.);
        let mut timing = Timing::default();
        timing.record(Duration::from_millis(2));
        timing.record(Duration::from_millis(6));
        assert_eq!(
            (timing.latest_ms, timing.average_ms, timing.peak_ms),
            (6., 4., 6.)
        );
        assert_eq!(timing.total_ns, 8_000_000);
        assert!(std::mem::size_of::<LocalTiming>() <= 512);
        assert!(std::mem::size_of::<InFlight>() <= 4096);
    }

    #[test]
    fn output_timing_matches_identity_not_fifo_and_forgets_old_slots() {
        let mut pending = InFlight::default();
        pending.begin(100);
        pending.begin(200);
        let now = Instant::now();
        assert!(pending.ready(None, Some(200), now).is_some());
        assert!(pending.ready(Some(0), None, now).is_some());
        assert!(pending.ready(Some(0), None, now).is_none());
        pending.begin(300);
        pending.begin(300);
        assert!(pending.ready(None, Some(300), Instant::now()).is_none());
        for n in 0..1000 {
            pending.begin(n);
        }
        assert!(pending.ready(None, Some(1), Instant::now()).is_none());
        assert!(pending.ready(None, Some(999), Instant::now()).is_some());
    }

    #[test]
    fn burst_catch_up_decodes_every_reference_but_reduces_display_work() {
        fn model(catch_up: bool, count: usize, render_us: u64) -> (Vec<i64>, u64, usize) {
            let mut q = Queue::default();
            for index in 0..count {
                assert!(q.submit(&[index as u8], index == 0, false, index as i64));
            }
            let mut decoded = Vec::new();
            let mut elapsed = 0;
            let mut displayed = 0;
            while let Some(frame) = q.pop() {
                decoded.push(frame.timestamp_100ns);
                elapsed += 2_000; // Same modeled decode cost for every reference.
                if !catch_up || !skip_display_for_backlog(q.report.queue_depth) {
                    elapsed += render_us;
                    displayed += 1;
                }
            }
            (decoded, elapsed, displayed)
        }
        let baseline = model(false, 24, 4_000);
        let catch_up = model(true, 24, 4_000);
        assert_eq!(baseline.0, catch_up.0);
        assert_eq!((baseline.1, baseline.2), (144_000, 24));
        assert_eq!((catch_up.1, catch_up.2), (56_000, 2));
        // No claimed improvement when display work is free or no burst exists.
        assert_eq!(model(false, 24, 0).1, model(true, 24, 0).1);
        assert_eq!(model(false, 1, 4_000), model(true, 1, 4_000));
        assert!(!skip_display_for_backlog(0));
        assert!(!skip_display_for_backlog(1));
        eprintln!("synthetic burst: baseline={}us/{} display submissions; catch-up={}us/{}; all {} references decoded", baseline.1, baseline.2, catch_up.1, catch_up.2, catch_up.0.len());
    }

    #[test]
    fn display_catch_up_drains_bursts_without_losing_the_tail_or_references() {
        let mut queue = Queue::with_display_policy(DisplayCatchUpPolicy::Adaptive);
        let mut identity = 0i64;
        for (burst, header_only) in [1, 2, 3, 12, 1, 24, 1]
            .into_iter()
            .flat_map(|len| [(len, false), (len, true)])
        {
            let first = identity;
            for offset in 0..burst {
                // Include parameter-set and random-access updates in the
                // decoded input sequence, not just ordinary predicted pictures.
                let idr = offset == 0;
                let parameters = offset == 0 || offset == 1;
                assert!(queue.submit(&[identity as u8], idr, parameters, identity));
                // Parameter sets may be standalone or prepended to a picture.
                queue.set_last_packet(0, !(header_only && offset == 1));
                identity += 1;
            }
            let mut decoded = Vec::new();
            let mut displayed = Vec::new();
            // This fixture represents an instantaneous burst drain, regardless
            // of descheduling on the test runner. Persistent-time cases below
            // advance an injected monotonic clock explicitly.
            let sample = Instant::now();
            while let Some(frame) = queue.pop_at(sample) {
                decoded.push((frame.timestamp_100ns, frame.idr, frame.parameters));
                if frame.picture && !queue.should_skip_display() {
                    displayed.push(frame.timestamp_100ns);
                }
                queue.recycle(frame.bytes);
            }
            let expected: Vec<_> = (first..identity)
                .enumerate()
                .map(|(offset, id)| (id, offset == 0, offset <= 1))
                .collect();
            assert_eq!(decoded, expected);
            let pictures: Vec<_> = (first..identity)
                .filter(|&id| !header_only || id != first + 1)
                .collect();
            assert_eq!(displayed, &pictures[pictures.len().saturating_sub(2)..]);
            if !header_only {
                assert_eq!(displayed.len(), burst.min(2));
                assert_eq!(displayed.last(), Some(&(identity - 1)));
            }
            assert_eq!(queue.report.queue_depth, 0);
            assert_eq!(queue.report.queue_bytes, 0);
            assert_eq!(queue.report.frames_dropped, 0);
            assert_eq!(queue.reset_generation, 0);
            assert!(!queue.report.waiting_for_idr);
        }
    }

    #[test]
    fn adaptive_catch_up_distinguishes_short_and_persistent_late_bursts() {
        fn drain(
            policy: DisplayCatchUpPolicy,
            arrivals: &[u64],
            tail: Option<&[u8]>,
        ) -> (Vec<i64>, Vec<i64>, u64) {
            let now = Instant::now();
            let mut queue = Queue::with_display_policy(policy);
            for index in 0..arrivals.len() {
                if let Some(bytes) = tail.filter(|_| index == arrivals.len() - 1) {
                    let info = crate::video_stream::Inspector::default()
                        .receive(bytes)
                        .unwrap();
                    assert!(queue.submit(bytes, info.idr, info.parameters, index as i64));
                    queue.set_last_packet(0, info.picture);
                } else {
                    assert!(queue.submit(&[index as u8], index == 0, false, index as i64));
                }
            }
            for frame in &mut queue.frames {
                frame.queued_at = now - CATCH_UP_LATE_WAIT;
            }
            let mut decoded = Vec::new();
            let mut displayed = Vec::new();
            for elapsed in arrivals {
                let frame = queue.pop_at(now + Duration::from_millis(*elapsed)).unwrap();
                decoded.push(frame.timestamp_100ns);
                if frame.picture && !queue.should_skip_display() {
                    displayed.push(frame.timestamp_100ns);
                }
                // Output, retry and original-surface checks must not each add
                // a history observation or count an activation again.
                let activations = queue.report.adaptive_display_catch_up_activations;
                let decision = queue.should_skip_display();
                assert_eq!(queue.should_skip_display(), decision);
                assert_eq!(
                    queue.report.adaptive_display_catch_up_activations,
                    activations
                );
                queue.recycle(frame.bytes);
            }
            assert_eq!(queue.report.frames_dropped, 0);
            assert_eq!(queue.report.queue_bytes, 0);
            assert_eq!(queue.reset_generation, 0);
            assert!(!queue.display_catch_up.aggressive);
            (
                decoded,
                displayed,
                queue.report.adaptive_display_catch_up_activations,
            )
        }
        use DisplayCatchUpPolicy::{Adaptive, Fixed};
        assert_eq!(
            drain(Adaptive, &[0, 2, 4, 6], None),
            drain(Fixed, &[0, 2, 4, 6], None)
        );
        let fixed = drain(Fixed, &[0, 50, 100, 150], None);
        let adaptive = drain(Adaptive, &[0, 50, 100, 150], None);
        assert_eq!(fixed.0, adaptive.0);
        assert_eq!(fixed.1, [2, 3]);
        assert_eq!(adaptive.1, [3]);
        assert_eq!((fixed.2, adaptive.2), (0, 1));
        // Parameter, SEI and access-unit-delimiter tails are parsed through the
        // real inspector; none may justify losing the preceding decoded image.
        for metadata in [
            &[0, 0, 1, 0x68, 0x80][..],
            &[0, 0, 1, 0x06, 0x80],
            &[0, 0, 1, 0x09, 0x80],
        ] {
            let headers = drain(Adaptive, &[0, 50, 100, 150], Some(metadata));
            assert_eq!(headers.0, fixed.0);
            assert_eq!(headers.1, [1, 2]);
            assert_eq!(
                headers.1,
                drain(Fixed, &[0, 50, 100, 150], Some(metadata)).1
            );
            assert_eq!(headers.2, 1);
        }
        let combined = [0, 0, 1, 0x67, 100, 0, 31, 0, 0, 1, 0x41, 0x80];
        assert_eq!(drain(Adaptive, &[0, 50, 100, 150], Some(&combined)).1, [3]);
        assert_eq!(drain(Adaptive, &[0, 20, 200, 220], None).2, 0);
        assert_eq!(drain(Adaptive, &[4000], None).1, [0]);
        assert!(std::mem::size_of::<DisplayCatchUp>() <= 64);
    }

    #[test]
    fn adaptive_catch_up_does_not_escalate_fresh_input_at_varied_frame_rates() {
        let now = Instant::now();
        for period_ns in [4_166_667, 6_944_444, 16_666_667, 16_680_567, 33_333_333] {
            let mut queue = Queue::with_display_policy(DisplayCatchUpPolicy::Adaptive);
            assert!(queue.submit(&[0], true, false, 0));
            for index in 1..=120 {
                assert!(queue.submit(&[1], false, false, index));
                let sample = now + Duration::from_nanos(period_ns * index as u64);
                queue.frames.front_mut().unwrap().queued_at = sample - Duration::from_millis(4);
                let frame = queue.pop_at(sample).unwrap();
                assert!(!queue.should_skip_display());
                queue.recycle(frame.bytes);
            }
            assert_eq!(queue.report.adaptive_display_catch_up_activations, 0);
        }
    }

    #[test]
    fn adaptive_catch_up_resets_history_at_recovery_and_encoder_boundaries() {
        let now = Instant::now();
        for rebuild in [false, true] {
            let mut queue = Queue::with_display_policy(DisplayCatchUpPolicy::Adaptive);
            for index in 0..4 {
                assert!(queue.submit(&[1], index == 0, false, index));
            }
            for frame in &mut queue.frames {
                frame.queued_at = now - CATCH_UP_LATE_WAIT;
            }
            for elapsed in [0, 50, 100] {
                let frame = queue.pop_at(now + Duration::from_millis(elapsed)).unwrap();
                queue.recycle(frame.bytes);
            }
            assert!(queue.should_skip_display());
            assert_eq!(queue.report.adaptive_display_catch_up_activations, 1);
            if rebuild {
                assert!(queue.encoder_rebuilt(now));
            } else {
                assert!(queue.recover(now));
            }
            assert!(!queue.display_catch_up.aggressive);
            assert!(queue.display_catch_up.late_since.is_none());
            assert!(queue.submit(&[2], true, false, 4));
            assert!(queue.submit(&[3], false, false, 5));
            queue.frames.front_mut().unwrap().queued_at = now - Duration::from_secs(1);
            queue.pop_at(now + Duration::from_secs(1)).unwrap();
            assert!(!queue.should_skip_display());
            assert_eq!(queue.report.adaptive_display_catch_up_activations, 1);
        }
    }
    #[test]
    fn late_refresh_failures_cannot_stop_a_new_or_recovered_generation() {
        let now = Instant::now();
        let mut q = Queue::default();
        assert!(q.submit(&[1], true, false, 0));
        assert!(q.recover(now));
        let old = q.reset_generation;
        assert!(q.recover(now + Duration::from_secs(1)));
        q.request_failed(old);
        assert_eq!(q.report.failure_stage, None);
        q.recovered(now);
        q.request_failed(q.reset_generation);
        assert_eq!(q.report.failure_stage, None);
        assert!(q.recover(now + Duration::from_secs(2)));
        q.request_failed(q.reset_generation);
        assert_eq!(
            q.report.failure_stage,
            Some("video-recovery-request-failed")
        );
    }
    #[test]
    fn format_changes_keep_queued_keys_and_do_not_spend_error_retries() {
        let mut queue = Queue::default();
        let now = Instant::now();
        assert!(queue.submit(&[1], true, true, 0));
        for _ in 0..8 {
            queue.begin_format_change(now, false);
        }
        assert!(queue.pop().unwrap().idr);
        assert_eq!(queue.reset_generation, 0);
        assert_eq!(queue.recovery_attempts, 0);
        assert!(queue.submit(&[2], true, true, 1));
        queue.begin_format_change(now, true);
        assert!(queue.take_keyframe_request(now).is_some());
        assert!(queue.pop().unwrap().idr);
        queue.recovered(now);
        assert!(queue.submit(&[3], false, false, 2));
        queue.begin_format_change(now, true);
        // A second boundary still respects the existing keyframe rate limit.
        assert!(queue.take_keyframe_request(now).is_none());
        queue.check_recovery(now + Duration::from_secs(5));
        assert_eq!(queue.report.failure_stage, Some("video-recovery-timeout"));
    }

    #[test]
    fn recovery_is_rate_limited_bounded_and_stops_on_timeout_or_cancellation() {
        let now = Instant::now();
        let mut q = Queue::default();
        assert!(q.submit(&[1], true, false, 0));
        assert!(q.recover(now));
        assert_eq!(
            q.take_keyframe_request(now),
            Some(crate::video_stream::Codec::H264)
        );
        assert_eq!(q.take_keyframe_request(now), None);
        assert!(q.recover(now + Duration::from_millis(10)));
        assert_eq!(
            q.take_keyframe_request(now + Duration::from_millis(999)),
            None
        );
        assert!(q
            .take_keyframe_request(now + Duration::from_secs(1))
            .is_some());
        q.recovered(now);
        assert!(q.recover(now + Duration::from_secs(2)));
        assert!(!q.recover(now + Duration::from_secs(3)));
        assert_eq!(q.report.failure_stage, Some("video-recovery-exhausted"));
        assert_eq!(q.take_keyframe_request(now + Duration::from_secs(10)), None);

        let mut q = Queue::default();
        assert!(q.submit(&[1], true, false, 0));
        assert!(q.recover(now));
        q.check_recovery(now + Duration::from_secs(5));
        assert_eq!(q.report.failure_stage, Some("video-recovery-timeout"));
        assert!(!q.report.recovering);
        let mut q = Queue {
            stopped: true,
            ..Default::default()
        };
        assert!(!q.recover(now));
        assert_eq!(q.take_keyframe_request(now), None);
    }
    #[test]
    fn isolated_stalls_replenish_the_budget_instead_of_accumulating_for_the_session() {
        let now = Instant::now();
        let mut q = Queue::default();
        // Replay the observed spacing: 192 s, 26 s, then 185 s between stalls.
        for (seconds, expected_attempt, decoded) in [
            (0, 1, 0),
            (192, 1, 11_000),
            (218, 2, 12_500),
            (403, 1, 23_000),
        ] {
            q.report.frames_decoded = decoded;
            assert!(q.recover(now + Duration::from_secs(seconds)));
            assert_eq!(q.recovery_attempts, expected_attempt);
            q.recovered(now + Duration::from_secs(seconds + 1));
            assert!(!q.report.recovering);
            assert!(q.report.failure_stage.is_none());
        }
    }

    #[test]
    fn recovery_health_requires_both_time_and_further_decoded_outputs() {
        let now = Instant::now();
        for (elapsed, outputs, expected) in [(29, 1000, 2), (30, 29, 2), (30, 30, 1)] {
            let mut q = Queue::default();
            q.report.frames_decoded = 100;
            assert!(q.recover(now));
            q.recovered(now + Duration::from_secs(1));
            q.report.frames_decoded += outputs;
            // Normal output notifications must not restart the health interval.
            q.recovered(now + Duration::from_secs(2));
            assert!(q.recover(now + Duration::from_secs(1 + elapsed)));
            assert_eq!(q.recovery_attempts, expected);
        }
    }

    #[test]
    fn elapsed_time_and_output_cannot_replenish_an_unrecovered_decoder() {
        let now = Instant::now();
        let mut q = Queue::default();
        for seconds in [0, 60, 120] {
            q.report.frames_decoded += 100;
            assert!(q.recover(now + Duration::from_secs(seconds)));
        }
        q.report.frames_decoded += 100;
        assert!(!q.recover(now + Duration::from_secs(180)));
        assert_eq!(q.report.failure_stage, Some("video-recovery-exhausted"));
    }

    #[test]
    fn brief_successes_do_not_enable_an_unbounded_recovery_loop() {
        let now = Instant::now();
        let mut q = Queue::default();
        for seconds in 0..3 {
            assert!(q.recover(now + Duration::from_secs(seconds)));
            q.report.frames_decoded += 60;
            q.recovered(now + Duration::from_secs(seconds));
        }
        assert!(!q.recover(now + Duration::from_secs(3)));
        assert_eq!(q.report.failure_stage, Some("video-recovery-exhausted"));
    }

    #[test]
    fn format_and_optional_setup_boundaries_interrupt_recovery_health() {
        let now = Instant::now();
        for needs_keyframe in [false, true] {
            let mut q = Queue::default();
            assert!(q.recover(now));
            q.recovered(now);
            q.report.frames_decoded = 100;
            q.begin_format_change(now + Duration::from_secs(10), needs_keyframe);
            assert!(q.recover(now + Duration::from_secs(31)));
            assert_eq!(q.recovery_attempts, 2);
        }
        let mut q = Queue::default();
        assert!(q.recover(now));
        q.recovered(now);
        q.report.frames_decoded = 100;
        q.optional_setup(true);
        assert!(q.recover_for(now + Duration::from_secs(31), "compressed_queue_full"));
        assert_eq!(q.recovery_attempts, 1);
        q.recovered(now + Duration::from_secs(32));
        q.optional_setup(false);
        assert!(q.recover(now + Duration::from_secs(90)));
        assert_eq!(q.recovery_attempts, 2);
    }

    #[test]
    fn replenished_budget_keeps_keyframe_rate_limit_and_timeout() {
        let now = Instant::now();
        let mut q = Queue::default();
        assert!(q.submit(&[1], true, false, 0));
        assert!(q.recover(now));
        q.recovered(now);
        q.report.frames_decoded = 100;
        // A recent format-boundary request shares the existing rate limiter.
        q.last_request = Some(now + Duration::from_secs(30));
        assert!(q.recover(now + Duration::from_secs(30)));
        assert_eq!(q.recovery_attempts, 1);
        assert!(q
            .take_keyframe_request(now + Duration::from_secs(30))
            .is_none());
        assert!(q
            .take_keyframe_request(now + Duration::from_secs(31))
            .is_some());
        q.check_recovery(now + Duration::from_secs(35));
        assert_eq!(q.report.failure_stage, Some("video-recovery-timeout"));
    }

    #[test]
    fn compressed_buffers_are_reused_only_after_the_frame_is_consumed() {
        let mut q = Queue::default();
        let data = vec![7; 1024];
        let pointer = data.as_ptr();
        assert!(q.submit_codec(data, true, false, 0, crate::video_stream::Codec::H264));
        assert!(q.take_buffer().is_empty());
        let frame = q.pop().unwrap();
        assert_eq!(frame.bytes.as_ptr(), pointer);
        q.recycle(frame.bytes);
        let reused = q.take_buffer();
        assert_eq!(reused.as_ptr(), pointer);
        assert!(reused.is_empty());
        q.recycle(reused);
        q.stopped = true;
        q.clear();
        assert!(q.free_buffers.is_empty());
        assert_eq!(q.free_bytes, 0);
    }
    #[test]
    fn queued_frames_preserve_codec_and_refuse_a_midstream_change() {
        use crate::video_stream::Codec;
        let mut q = Queue::default();
        assert!(q.submit_codec(vec![1], false, true, 0, Codec::Hevc));
        assert_eq!(q.pop().unwrap().codec, Codec::Hevc);
        assert!(q.submit_codec(vec![2], true, false, 1, Codec::Hevc));
        assert!(!q.submit_codec(vec![3], true, false, 2, Codec::H264));
        assert_eq!(
            q.report.failure_stage,
            Some("video-unexpected-codec-change")
        );
        assert_eq!(q.report.queue_depth, 0);
    }
    #[test]
    fn gpu_output_alone_does_not_establish_hardware_decoding() {
        let mut snapshot = Snapshot {
            decoder_initialized: true,
            gpu_surface_output: true,
            ..Default::default()
        };
        assert_eq!(snapshot.hardware_decode_status(), "Not reported");
        snapshot.d3d11_decoder_surface = Some(false);
        assert_eq!(snapshot.hardware_decode_status(), "Not reported");
        snapshot.d3d11_decoder_surface = Some(true);
        assert_eq!(
            snapshot.hardware_decode_status(),
            "Likely (D3D11 decoder surface)"
        );
        assert_eq!(snapshot.hardware_decode, None);
        snapshot.hardware_decode = Some(false);
        assert_eq!(snapshot.hardware_decode_status(), "No");
    }
    #[test]
    fn drop_newest_overflow_keeps_queued_frames_and_drops_only_new_arrivals() {
        let now = Instant::now();
        let mut q = Queue::default();
        q.use_drop_newest_policy();
        for index in 0..MAX_FRAMES {
            assert!(q.submit(&[index as u8], index == 0, false, index as i64));
        }
        // Both pictures and parameter/IDR packets follow the same full-queue policy.
        for (idr, parameters) in [(false, false), (true, false), (false, true)] {
            assert!(!q.submit(&[255], idr, parameters, 100));
            assert_eq!(q.report.queue_depth, MAX_FRAMES);
            assert_eq!(q.report.queue_bytes, MAX_FRAMES);
            assert_eq!(q.reset_generation, 0);
            assert_eq!(q.recovery_attempts, 0);
            assert!(!q.report.recovering);
            assert!(!q.report.waiting_for_idr);
            assert!(q.take_keyframe_request(now).is_none());
            assert!(q.report.failure_stage.is_none());
        }
        assert_eq!(q.overflow_drops, 3);
        assert_eq!(q.report.frames_dropped, 3);
        for index in 0..MAX_FRAMES {
            let frame = q.pop().unwrap();
            assert_eq!(frame.bytes, [index as u8]);
            assert_eq!(frame.timestamp_100ns, index as i64);
        }
        // The worker can resume on the next ordinary picture without a stream restart.
        assert!(q.submit(&[42], false, false, 101));
        assert_eq!(q.pop().unwrap().bytes, [42]);
    }

    #[test]
    fn repeated_phaze_queue_pressure_never_exhausts_a_decoder_error_budget() {
        let now = Instant::now();
        let mut q = Queue::default();
        q.use_drop_newest_policy();
        for attempt in 0..3 {
            assert!(q.recover(now + Duration::from_secs(attempt)));
            q.recovered(now + Duration::from_secs(attempt));
        }
        for burst in 0..8 {
            for index in 0..MAX_FRAMES {
                assert!(q.submit(&[1], index == 0, false, index as i64));
            }
            for _ in 0..5 {
                assert!(!q.submit(&[2], false, false, 100));
            }
            assert_eq!(q.recovery_attempts, 3);
            assert_eq!(q.reset_generation, 3);
            assert!(q.report.failure_stage.is_none());
            assert!(q
                .take_keyframe_request(now + Duration::from_secs(60 * burst))
                .is_none());
            while let Some(frame) = q.pop() {
                q.recycle(frame.bytes);
            }
        }
        assert_eq!(q.overflow_drops, 40);
        assert_eq!(q.report.frames_dropped, 40);
        // A genuine fourth decoder failure still follows the existing bounded policy.
        assert!(!q.recover(now + Duration::from_secs(600)));
        assert_eq!(q.report.failure_stage, Some("video-recovery-exhausted"));
    }

    #[test]
    fn drop_newest_byte_budget_drops_incoming_buffers_and_preserves_input_validation() {
        let mut q = Queue::default();
        q.use_drop_newest_policy();
        let packet_bytes = MAX_ENCODED_MESSAGE.min(MAX_BYTES);
        for index in 0..MAX_BYTES / packet_bytes {
            assert!(q.submit_codec(
                vec![1; packet_bytes],
                index == 0,
                false,
                index as i64,
                crate::video_stream::Codec::H264
            ));
        }
        assert!(!q.submit(&[2], false, false, 99));
        assert_eq!(q.report.queue_depth, MAX_BYTES / packet_bytes);
        assert_eq!(q.report.queue_bytes, MAX_BYTES);
        let mut retained_bytes = 0;
        while let Some(frame) = q.pop() {
            retained_bytes += frame.bytes.len();
        }
        assert_eq!(retained_bytes, MAX_BYTES);
        assert!(q.report.failure_stage.is_none());
        assert!(!q.submit_codec_limit(
            vec![3; 9],
            true,
            false,
            2,
            crate::video_stream::Codec::H264,
            8
        ));
        assert_eq!(q.report.failure_stage, Some("video-input-too-large"));
    }

    #[test]
    fn drop_newest_setup_pressure_does_not_restart_the_stream_or_disable_native_watchdogs() {
        let now = Instant::now();
        let mut q = Queue::default();
        q.use_drop_newest_policy();
        q.optional_setup(true);
        q.begin_native_call(NativeOperation::Setup, now);
        for _ in 0..MAX_FRAMES {
            assert!(q.submit(&[1], true, false, 0));
        }
        assert!(!q.submit(&[2], true, false, 1));
        assert_eq!(q.report.queue_depth, MAX_FRAMES);
        assert_eq!(q.report.recovery_reason, None);
        assert!(q.take_keyframe_request(now).is_none());
        q.check_native_call(now + Duration::from_secs(10));
        assert_eq!(
            q.report.failure_stage,
            Some("video-native-setup-timeout-restart-required")
        );
    }

    #[test]
    fn overflow_discards_dependencies_and_waits_for_a_new_keyframe() {
        let mut q = Queue::default();
        for _ in 0..MAX_FRAMES {
            assert!(q.submit(&[1, 2, 3], true, false, 0));
        }
        assert!(!q.submit(&[4], false, false, 0));
        assert_eq!(q.report.failure_stage, None);
        assert!(q.report.recovering);
        assert!(q.report.waiting_for_idr);
        assert_eq!(q.reset_generation, 1);
        assert_eq!(q.report.queue_depth, 0);
        assert_eq!(q.report.queue_bytes, 0);
        assert_eq!(q.report.frames_dropped, MAX_FRAMES as u64 + 1);
        assert!(!q.submit(&[5], false, false, 0));
        assert!(q.submit(&[6], true, false, 0));
        assert_eq!(q.pop().unwrap().bytes, vec![6]);
    }
    #[test]
    fn parameter_sets_can_precede_idr_but_delta_cannot_start_decoder() {
        let mut q = Queue::default();
        assert!(!q.submit(&[1], false, false, 0));
        assert!(q.submit(&[2], false, true, 1));
        assert!(q.report.waiting_for_idr);
        assert!(q.submit(&[3], true, false, 2));
        assert!(!q.report.waiting_for_idr);
        assert!(q.submit(&[4], false, false, 3));
        assert_eq!(q.pop().unwrap().bytes.as_slice(), &[2]);
        let frame = q.pop().unwrap();
        assert!(frame.idr);
        assert_eq!(frame.timestamp_100ns, 2);
        q.clear();
        assert_eq!(q.report.queue_bytes, 0);
    }
    #[test]
    fn stopped_and_oversized_input_are_never_retained() {
        let mut q = Queue {
            stopped: true,
            ..Default::default()
        };
        assert!(!q.submit(b"private-video", true, false, 0));
        assert_eq!(q.report.frames_queued, 0);
        let mut q = Queue::default();
        assert!(!q.submit(&vec![0; MAX_ENCODED_MESSAGE + 1], true, false, 0));
        assert_eq!(q.report.queue_bytes, 0);
        assert!(!serde_json::to_string(&q.report)
            .unwrap()
            .contains("private-video"));
    }
}

#[cfg(test)]
mod optional_warmup_tests {
    use super::*;
    #[test]
    fn optional_effect_reuse_does_not_mask_decoder_errors_or_unknown_resets() {
        assert!(can_preserve_effect(None)); // explicit encoder rebuild
        assert!(can_preserve_effect(Some("optional_video_setup_backlog")));
        assert!(can_preserve_effect(Some("compressed_queue_full")));
        assert!(!can_preserve_effect(Some("decoder_recovery")));
        assert!(!can_preserve_effect(Some("unknown_future_failure")));
    }
    #[test]
    fn optional_warmup_overflow_restarts_once_after_setup_with_fresh_keyframe() {
        let mut queue = Queue::default();
        let start = Instant::now();
        queue.begin_native_call(NativeOperation::Setup, start);
        queue.optional_setup(true);
        for _ in 0..MAX_FRAMES {
            assert!(queue.submit(&[1], true, false, 0));
        }
        assert!(!queue.submit(&[1], true, false, 0));
        let generation = queue.reset_generation;
        assert_eq!(queue.recovery_attempts, 0);
        assert_eq!(queue.report.queue_depth, 0);
        assert_eq!(
            queue.report.recovery_reason,
            Some("optional_video_setup_backlog")
        );
        // Further IDRs and deltas are all stale until the blocked GPU worker
        // has finished initialization. No second recovery / queue filling.
        for index in 0..5 * MAX_FRAMES {
            assert!(!queue.submit(&[1], index % 10 == 0, false, index as i64));
            assert_eq!(queue.reset_generation, generation);
            assert_eq!(queue.report.queue_depth, 0);
        }
        assert!(queue.take_keyframe_request(start).is_none());
        assert!(queue.report.failure_stage.is_none());
        queue.optional_setup(false);
        assert!(queue.take_keyframe_request(start).is_some());
        assert!(queue.take_keyframe_request(start).is_none());
        assert!(!queue.submit(&[1], false, false, 1));
        assert!(queue.submit(&[1], true, false, 2));
        assert!(queue.submit(&[1], false, false, 3));
        assert_eq!(queue.pop().unwrap().timestamp_100ns, 2);
        assert_eq!(queue.pop().unwrap().timestamp_100ns, 3);
        assert_eq!(queue.recovery_attempts, 0);
        assert_eq!(queue.report.failure_stage, None);
        queue.check_native_call(start + Duration::from_secs(10));
        assert_eq!(
            queue.report.failure_stage,
            Some("video-native-setup-timeout-restart-required")
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod native_limit_tests {
    use super::*;
    #[test]
    fn linux_native_frame_budget_preserves_control_limit_and_total_queue_bound() {
        let size = MAX_ENCODED_MESSAGE + 1;
        let mut legacy = Queue::default();
        assert!(!legacy.submit_codec(
            vec![0; size],
            true,
            false,
            0,
            crate::video_stream::Codec::Hevc
        ));
        let mut native = Queue::default();
        assert!(native.submit_native_codec(
            vec![0; size],
            true,
            false,
            0,
            crate::video_stream::Codec::Hevc
        ));
        assert_eq!(native.report.queue_bytes, size);
        native.clear();
        assert!(native.submit_native_codec(
            vec![0; MAX_BYTES],
            true,
            false,
            0,
            crate::video_stream::Codec::Hevc
        ));
        assert!(!native.submit_native_codec(
            vec![0; 1],
            false,
            false,
            0,
            crate::video_stream::Codec::Hevc
        ));
        assert!(native.report.queue_bytes <= MAX_BYTES);
        let mut oversized = Queue::default();
        assert!(!oversized.submit_native_codec(
            vec![0; MAX_BYTES + 1],
            true,
            false,
            0,
            crate::video_stream::Codec::Hevc
        ));
        assert_eq!(oversized.report.queue_bytes, 0);
    }
}
