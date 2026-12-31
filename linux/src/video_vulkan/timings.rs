//! Optional diagnostics. Read four timestamps only after the existing decode
//! fence retires. No WAIT flag, image mapping, copy command or extra submission.
use crate::video_output::Timing;
use ash::vk;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Timings {
    pub upload: Timing,
    pub submit: Timing,
    gpu: Timing,
    preparation: Timing,
    barriers: Timing,
    invalid_barriers: u64,
    barriers_below_tick: u64,
    slot_wait: Timing,
    invalid_preparation: u64,
    below_tick: u64,
    skipped: u64,
    invalid: u64,
}

fn elapsed_ns(bits: u32, period: f32, [begin, end]: [u64; 2]) -> Option<Duration> {
    if !(1..=64).contains(&bits) || !period.is_finite() || period <= 0. {
        return None;
    }
    let mask = u64::MAX >> (64 - bits);
    let ticks = end.wrapping_sub(begin) & mask;
    Duration::try_from_secs_f64(ticks as f64 * f64::from(period) * 1e-9).ok()
}

fn summary(t: &Timing) -> serde_json::Value {
    if t.count == 0 {
        return serde_json::Value::Null;
    }
    serde_json::json!({"count":t.count,"latest_ms":t.latest_ms,"average_ms":t.average_ms,"peak_ms":t.peak_ms})
}

impl Timings {
    pub fn report(&self, enabled: bool) -> serde_json::Value {
        serde_json::json!({
            "bitstream_upload":summary(&self.upload),
            "queue_submit_cpu":summary(&self.submit),
            "gpu_decode_window":summary(&self.gpu),
            "gpu_pre_decode_window":summary(&self.preparation),
            "gpu_barrier_window":summary(&self.barriers),
            "invalid_barrier_samples":self.invalid_barriers,"barriers_below_tick":self.barriers_below_tick,
            "invalid_pre_decode_samples":self.invalid_preparation,
            "pre_decode_below_tick": self.below_tick,
            "slot_wait_cpu":summary(&self.slot_wait),
            "timestamp_queries":enabled,
            "unavailable_samples":self.skipped,
            "invalid_samples":self.invalid
        })
    }

    // A fenced command cannot take longer than the enclosing CPU interval.
    // Reject ambiguous wraps as well as inconsistent timestamp domains.
    fn bounded(
        invalid: &mut u64,
        bits: u32,
        period: f32,
        data: [u64; 2],
        enclosing: Duration,
    ) -> Option<Duration> {
        let duration = elapsed_ns(bits, period, data).filter(|&d| {
            let wrap_ns = (1_u128 << bits) as f64 * f64::from(period);
            !d.is_zero()
                && (enclosing.as_nanos() as f64) < wrap_ns
                && d <= enclosing.saturating_add(Duration::from_micros(20))
        });
        if duration.is_none() {
            *invalid = invalid.saturating_add(1);
        }
        duration
    }

    pub fn waited(&mut self, elapsed: Duration) {
        self.slot_wait.record(elapsed);
    }

    // The first interval includes scheduling and barriers, not just semaphore
    // stalls. Only the matching BOTTOM pair contributes to decode duration.
    fn sample(
        &mut self,
        bits: u32,
        period: f32,
        [entry, prior, begin, end]: [u64; 4],
        wall: Duration,
    ) {
        // Keep the scheduling-inclusive TOP window distinct from the
        // BOTTOM-to-BOTTOM interval around the acquire barriers.
        for (first, below, invalid, metric) in [
            (
                entry,
                &mut self.below_tick,
                &mut self.invalid_preparation,
                &mut self.preparation,
            ),
            (
                prior,
                &mut self.barriers_below_tick,
                &mut self.invalid_barriers,
                &mut self.barriers,
            ),
        ] {
            // Adjacent timestamps can land on the same hardware tick. Preserve
            // this as a separate outcome, never invent a zero-duration sample.
            if (1..=64).contains(&bits)
                && period.is_finite()
                && period > 0.
                && ((first ^ begin) & (u64::MAX >> (64 - bits))) == 0
                && (wall.as_nanos() as f64) < (1u128 << bits) as f64 * f64::from(period)
            {
                *below += 1;
            } else if let Some(duration) =
                Self::bounded(invalid, bits, period, [first, begin], wall)
            {
                metric.record(duration);
            }
        }
        let value = Self::bounded(&mut self.invalid, bits, period, [begin, end], wall);
        if let Some(d) = value {
            self.observe(Some(d));
        }
    }

    fn observe(&mut self, value: Option<Duration>) {
        if let Some(duration) = value {
            self.gpu.record(duration);
        } else {
            self.skipped = self.skipped.saturating_add(1);
        }
    }

    pub fn start() -> Option<Instant> {
        crate::event_log::enabled().then(Instant::now)
    }
}

pub(super) struct Stamp {
    pub pool: vk::QueryPool,
    started: Option<Instant>,
}

impl Stamp {
    pub fn new(raw: &ash::Device, enabled: bool) -> Self {
        let pool = if enabled {
            let info = vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(4);
            // Diagnostics must not prevent playback on unsupported drivers.
            unsafe { raw.create_query_pool(&info, None) }.unwrap_or_default()
        } else {
            vk::QueryPool::null()
        };
        Self {
            pool,
            started: None,
        }
    }

    pub unsafe fn begin(&mut self, raw: &ash::Device, cmd: vk::CommandBuffer, sample: bool) {
        self.started = (sample && self.pool != vk::QueryPool::null()).then(Instant::now);
        if self.started.is_some() {
            unsafe {
                raw.cmd_reset_query_pool(cmd, self.pool, 0, 4);
                raw.cmd_write_timestamp(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, self.pool, 0);
            }
        }
    }
    pub unsafe fn before_barriers(&self, raw: &ash::Device, cmd: vk::CommandBuffer) {
        if self.started.is_some() {
            unsafe {
                raw.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.pool, 1);
            }
        }
    }
    pub unsafe fn decode(&self, raw: &ash::Device, cmd: vk::CommandBuffer) {
        if self.started.is_some() {
            unsafe {
                // Use the same pipeline stage for both timestamps.
                raw.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.pool, 2);
            }
        }
    }
    pub unsafe fn end(&self, raw: &ash::Device, cmd: vk::CommandBuffer) {
        if self.started.is_some() {
            unsafe {
                raw.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.pool, 3);
            }
        }
    }
    pub unsafe fn completed(
        &self,
        raw: &ash::Device,
        bits: u32,
        period: f32,
        timings: &mut Timings,
    ) {
        let Some(start) = self.started else {
            return;
        };
        let mut data = [0u64; 4];
        let wall = start.elapsed();
        if unsafe {
            raw.get_query_pool_results(self.pool, 0, &mut data, vk::QueryResultFlags::TYPE_64)
        }
        .is_ok()
        {
            timings.sample(bits, period, data, wall);
        } else {
            timings.observe(None);
        }
    }
}

#[test]
fn timestamps_respect_valid_bits_and_never_report_missing_as_zero() {
    assert_eq!(elapsed_ns(64, 2., [10, 14]), Some(Duration::from_nanos(8)));
    assert_eq!(
        elapsed_ns(36, 1., [(1 << 36) - 2, 1]),
        Some(Duration::from_nanos(3))
    );
    assert_eq!(
        elapsed_ns(64, 1., [u64::MAX, 0]),
        Some(Duration::from_nanos(1))
    );
    for (bits, period) in [(0, 1.), (65, 1.), (32, f32::NAN), (64, 0.)] {
        assert!(elapsed_ns(bits, period, [1, 2]).is_none());
    }
    let mut t = Timings::default();
    assert!(t.report(false)["gpu_decode_window"].is_null());
    t.observe(None);
    t.observe(Some(Duration::from_millis(2)));
    t.observe(Some(Duration::from_millis(4)));
    t.upload.record(Duration::from_micros(500));
    let report = t.report(true);
    assert_eq!(report["unavailable_samples"], 1);
    assert_eq!(report["gpu_decode_window"]["count"], 2);
    assert_eq!(report["gpu_decode_window"]["average_ms"], 3.);
    assert_eq!(report["gpu_decode_window"]["peak_ms"], 4.);
    assert_eq!(report["bitstream_upload"]["latest_ms"], 0.5);
    assert!(report["queue_submit_cpu"].is_null());
}

#[test]
fn rejects_stale_or_ambiguous_measurements_without_poisoning_averages() {
    let mut t = Timings::default();
    let wall = Duration::from_millis(20);
    for data in [[0, 0], [1, 104_948_549_870], [3, 2], [0, 296_440_442_000]] {
        assert!(Timings::bounded(&mut t.invalid, 64, 1., data, wall).is_none());
    }
    assert!(Timings::bounded(&mut t.invalid, 32, 1., [7, 10], Duration::from_secs(5)).is_none());
    let valid = Timings::bounded(&mut t.invalid, 32, 1., [u64::from(u32::MAX) - 1, 1], wall);
    assert_eq!(valid, Some(Duration::from_nanos(3)));
    t.observe(valid);
    let r = t.report(true);
    assert_eq!(r["invalid_samples"], 5);
    assert_eq!(r["gpu_decode_window"]["count"], 1);
}

#[test]
fn broken_entry_does_not_discard_valid_decode_or_poison_waits() {
    let mut t = Timings::default();
    t.sample(64, 1., [200, 0, 1, 1001], Duration::from_millis(1));
    t.sample(64, 1., [1, 2, 5, 104_948_549_870], Duration::from_millis(1));
    t.waited(Duration::from_millis(1));
    let report = t.report(true);
    assert_eq!(report["invalid_pre_decode_samples"], 1);
    assert_eq!(report["invalid_samples"], 1);
    assert_eq!(report["gpu_pre_decode_window"]["count"], 1);
    assert_eq!(report["slot_wait_cpu"]["latest_ms"], 1.);
    assert_eq!(report["gpu_decode_window"]["count"], 1);
    assert_eq!(report["unavailable_samples"], 0);
}

#[test]
fn same_tick_is_distinct_from_missing_and_invalid() {
    let mut t = Timings::default();
    for entry in [4, 4 + (1u64 << 36)] {
        t.sample(36, 83.3333, [entry, 4, 4, 50_004], Duration::from_millis(9));
    }
    assert_eq!(t.below_tick, 2);
    assert_eq!(t.barriers_below_tick, 2);
    assert_eq!(t.invalid_preparation, 0);
    assert_eq!(t.preparation.count, 0);
    assert_eq!(t.gpu.count, 2);
    t.sample(0, 0., [0; 4], Duration::ZERO);
    assert_eq!(t.invalid_preparation, 1);
}

#[cfg(test)]
mod fixture {
    use super::*;
    use ash::vk::Handle;
    use std::{
        ffi::c_void,
        sync::atomic::{AtomicU32, Ordering},
    };

    static CALLS: AtomicU32 = AtomicU32::new(0);
    unsafe extern "system" fn create(
        _: vk::Device,
        info: *const vk::QueryPoolCreateInfo<'_>,
        _: *const vk::AllocationCallbacks<'_>,
        out: *mut vk::QueryPool,
    ) -> vk::Result {
        let info = unsafe { &*info };
        if info.query_count != 4 || info.query_type != vk::QueryType::TIMESTAMP {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        }
        unsafe { out.write(vk::QueryPool::from_raw(1)) };
        vk::Result::SUCCESS
    }
    unsafe extern "system" fn reset(
        _: vk::CommandBuffer,
        _: vk::QueryPool,
        first: u32,
        count: u32,
    ) {
        if first == 0 && count == 4 {
            CALLS.fetch_or(1, Ordering::Relaxed);
        }
    }
    unsafe extern "system" fn stamp(
        _: vk::CommandBuffer,
        stage: vk::PipelineStageFlags,
        _: vk::QueryPool,
        index: u32,
    ) {
        if index == 3 && stage == vk::PipelineStageFlags::BOTTOM_OF_PIPE {
            CALLS.fetch_or(32, Ordering::Relaxed);
        }
        if index == 0 && stage == vk::PipelineStageFlags::TOP_OF_PIPE {
            CALLS.fetch_or(16, Ordering::Relaxed);
        }
        if index == 1 && stage == vk::PipelineStageFlags::BOTTOM_OF_PIPE {
            CALLS.fetch_or(2, Ordering::Relaxed);
        }
        if index == 2 && stage == vk::PipelineStageFlags::BOTTOM_OF_PIPE {
            CALLS.fetch_or(4, Ordering::Relaxed);
        }
    }
    unsafe extern "system" fn results(
        _: vk::Device,
        _: vk::QueryPool,
        first: u32,
        count: u32,
        size: usize,
        data: *mut c_void,
        stride: u64,
        flags: vk::QueryResultFlags,
    ) -> vk::Result {
        if first != 0
            || count != 4
            || size != 32
            || stride != 8
            || flags != vk::QueryResultFlags::TYPE_64
        {
            return vk::Result::NOT_READY;
        }
        unsafe { data.cast::<[u64; 4]>().write([1, 2, 3, 1_000_003]) };
        CALLS.fetch_or(8, Ordering::Relaxed);
        vk::Result::SUCCESS
    }

    #[test]
    fn nonblocking_timestamp_dispatch_only_for_sampled_jobs() {
        // All calls use the fake dispatch table. No Vulkan loader or GPU required.
        let raw = unsafe {
            ash::Device::load_with(
                |name| match name.to_bytes() {
                    b"vkCreateQueryPool" => {
                        create as vk::PFN_vkCreateQueryPool as *const () as *const c_void
                    }
                    b"vkCmdResetQueryPool" => {
                        reset as vk::PFN_vkCmdResetQueryPool as *const () as *const c_void
                    }
                    b"vkCmdWriteTimestamp" => {
                        stamp as vk::PFN_vkCmdWriteTimestamp as *const () as *const c_void
                    }
                    b"vkGetQueryPoolResults" => {
                        results as vk::PFN_vkGetQueryPoolResults as *const () as *const c_void
                    }
                    _ => std::ptr::null(),
                },
                vk::Device::null(),
            )
        };
        let cmd = vk::CommandBuffer::null();
        let mut timings = Timings::default();
        for (enabled, sample) in [(false, true), (true, false), (true, true)] {
            CALLS.store(0, Ordering::Relaxed);
            let mut query = Stamp::new(&raw, enabled);
            unsafe {
                query.begin(&raw, cmd, sample);
                query.before_barriers(&raw, cmd);
                query.decode(&raw, cmd);
                query.end(&raw, cmd);
                query.started = query.started.map(|at| at - Duration::from_millis(5));
                query.completed(&raw, 64, 1., &mut timings);
            }
            assert_eq!(
                CALLS.load(Ordering::Relaxed),
                if enabled && sample { 63 } else { 0 }
            );
        }
        assert_eq!(timings.preparation.count, 1);
        assert_eq!(timings.gpu.count, 1);
        assert_eq!(timings.gpu.latest_ms, 1.);
    }
}
