//! Optional diagnostics. Read two timestamps only after the existing decode
//! fence retires. No WAIT flag, image mapping, copy command or extra submission.
use crate::video_output::Timing;
use ash::vk;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Timings {
    pub upload: Timing,
    pub submit: Timing,
    gpu: Timing,
    skipped: u64,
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
            "timestamp_queries":enabled,
            "unavailable_samples":self.skipped
        })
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
    sampled: bool,
}

impl Stamp {
    pub fn new(raw: &ash::Device, enabled: bool) -> Self {
        let pool = if enabled {
            let info = vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2);
            // Diagnostics must not prevent playback on unsupported drivers.
            unsafe { raw.create_query_pool(&info, None) }.unwrap_or_default()
        } else {
            vk::QueryPool::null()
        };
        Self {
            pool,
            sampled: false,
        }
    }

    pub unsafe fn begin(&mut self, raw: &ash::Device, cmd: vk::CommandBuffer, sample: bool) {
        self.sampled = sample && self.pool != vk::QueryPool::null();
        if self.sampled {
            unsafe {
                raw.cmd_reset_query_pool(cmd, self.pool, 0, 2);
                raw.cmd_write_timestamp(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, self.pool, 0);
            }
        }
    }
    pub unsafe fn end(&self, raw: &ash::Device, cmd: vk::CommandBuffer) {
        if self.sampled {
            unsafe {
                raw.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.pool, 1);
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
        if !self.sampled {
            return;
        }
        let mut data = [0u64; 2];
        let value = unsafe {
            raw.get_query_pool_results(self.pool, 0, &mut data, vk::QueryResultFlags::TYPE_64)
        }
        .ok()
        .and_then(|_| elapsed_ns(bits, period, data));
        timings.observe(value);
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
        if info.query_count != 2 || info.query_type != vk::QueryType::TIMESTAMP {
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
        if first == 0 && count == 2 {
            CALLS.fetch_or(1, Ordering::Relaxed);
        }
    }
    unsafe extern "system" fn stamp(
        _: vk::CommandBuffer,
        stage: vk::PipelineStageFlags,
        _: vk::QueryPool,
        index: u32,
    ) {
        if index == 0 && stage == vk::PipelineStageFlags::TOP_OF_PIPE {
            CALLS.fetch_or(2, Ordering::Relaxed);
        }
        if index == 1 && stage == vk::PipelineStageFlags::BOTTOM_OF_PIPE {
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
            || count != 2
            || size != 16
            || stride != 8
            || flags != vk::QueryResultFlags::TYPE_64
        {
            return vk::Result::NOT_READY;
        }
        unsafe { data.cast::<[u64; 2]>().write([3, 1_000_003]) };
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
                query.end(&raw, cmd);
                query.completed(&raw, 64, 1., &mut timings);
            }
            assert_eq!(
                CALLS.load(Ordering::Relaxed),
                if enabled && sample { 15 } else { 0 }
            );
        }
        assert_eq!(timings.gpu.count, 1);
        assert_eq!(timings.gpu.latest_ms, 1.);
    }
}
