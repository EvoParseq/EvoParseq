//! Live PDH queries stay on their owning sampler thread.
use crate::load::{Latest, Load, Sample};
use std::sync::mpsc::{self, RecvTimeoutError};
/// Dropping the sender stops the sampler without waiting in the media loop.
pub fn start(slot: &Latest) -> Option<mpsc::Sender<()>> {
    let (guard, stop) = mpsc::channel();
    let slot = slot.clone();
    std::thread::Builder::new()
        .name("stream-load".into())
        .spawn(move || {
            let mut sampler = Sampler::new();
            while stop.recv_timeout(crate::load::SAMPLE_INTERVAL) == Err(RecvTimeoutError::Timeout)
            {
                slot.publish(sampler.read());
            }
        })
        .ok()?;
    Some(guard)
}
fn engine_kind(name: &[u16]) -> String {
    let mut name = String::from_utf16_lossy(name);
    name.make_ascii_lowercase();
    name.rsplit_once("_engtype_")
        .map_or("", |(_, kind)| kind.split('#').next().unwrap_or_default())
        .to_owned()
}
use std::{
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::FILETIME,
    System::{
        Performance::*,
        Threading::{
            GetActiveProcessorCount, GetCurrentProcess, GetProcessTimes, ALL_PROCESSOR_GROUPS,
        },
    },
};

fn ticks() -> Option<u64> {
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: the four outputs are disjoint, the pseudo handle is borrowed.
    if unsafe { GetProcessTimes(GetCurrentProcess(), created, exited, kernel, user) } == 0 {
        return None;
    }
    let value = |v: &FILETIME| (u64::from(v.dwHighDateTime) << 32) | u64::from(v.dwLowDateTime);
    value(kernel).checked_add(value(user))
}
fn cpu_percent(old: u64, new: u64, period: Duration, cpus: u32) -> Option<f64> {
    let ratio = new.checked_sub(old)? as f64 * 1e-5 / (period.as_secs_f64() * f64::from(cpus));
    ratio.is_finite().then(|| ratio.min(100.0))
}
struct Engines {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    prefix: Vec<u16>,
    storage: Vec<PDH_FMT_COUNTERVALUE_ITEM_W>,
}
impl Drop for Engines {
    fn drop(&mut self) {
        // SAFETY: only constructed for a successful open. Closing releases the counter.
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}
fn valid_engine(name: &[u16], prefix: &[u16], status: u32, value: f64) -> Option<f64> {
    (name.starts_with(prefix)
        && matches!(status, PDH_CSTATUS_NEW_DATA | PDH_CSTATUS_VALID_DATA)
        && value.is_finite()
        && value >= 0.0)
        .then_some(value)
}
impl Engines {
    fn open() -> Option<Self> {
        let mut query = ptr::null_mut();
        // SAFETY: live source, one writable query handle.
        if unsafe { PdhOpenQueryW(ptr::null(), 0, &mut query) } != 0 {
            return None;
        }
        let mut s = Self {
            query,
            counter: ptr::null_mut(),
            prefix: format!("pid_{}_", std::process::id())
                .encode_utf16()
                .collect(),
            storage: Vec::new(),
        };
        let path = windows_sys::w!(r"\GPU Engine(*)\Utilization Percentage");
        // SAFETY: static, nul-terminated English path. Array retrieval handles changing instances.
        if unsafe { PdhAddEnglishCounterW(query, path, 0, &mut s.counter) } != 0 {
            return None;
        }
        // SAFETY: seed the rate counter with an initial sample.
        unsafe {
            PdhCollectQueryData(query);
        }
        Some(s)
    }
    fn sample(&mut self, load: &mut Load) -> Option<()> {
        // SAFETY: both handles belong to this logger thread. Size and count are
        // validated before reading the aligned item and string storage.
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return None;
            }
            let mut count = 0;
            let mut bytes = 0;
            if PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut bytes,
                &mut count,
                ptr::null_mut(),
            ) != PDH_MORE_DATA
                || bytes == 0
                || bytes > 4 * 1024 * 1024
            {
                return None;
            }
            let allocated = bytes as usize;
            let stride = std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            self.storage
                .resize_with(allocated.div_ceil(stride), Default::default);
            if PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut bytes,
                &mut count,
                self.storage.as_mut_ptr(),
            ) != 0
                || count as usize > allocated / stride
            {
                return None;
            }
            let base = self.storage.as_ptr() as usize;

            for item in &self.storage[..count as usize] {
                let name = item.szName;
                if allocated < self.prefix.len() * 2
                    || !name.is_aligned()
                    || (name as usize) < base + count as usize * stride
                    || (name as usize) > base + allocated - self.prefix.len() * 2
                {
                    continue;
                }
                let v = item.FmtValue;
                if !matches!(v.CStatus, PDH_CSTATUS_NEW_DATA | PDH_CSTATUS_VALID_DATA) {
                    continue;
                }
                // Read just the process prefix. No counter names or identifiers are logged.
                let short = std::slice::from_raw_parts(name, self.prefix.len());
                if let Some(value) =
                    valid_engine(short, &self.prefix, v.CStatus, v.Anonymous.doubleValue)
                {
                    // PDH stores the nul-terminated name in the same allocation.
                    let limit = (base + allocated - name as usize) / 2;
                    let len = (self.prefix.len()..limit.min(512)).find(|&n| *name.add(n) == 0);
                    if let Some(len) = len {
                        load.record(&engine_kind(std::slice::from_raw_parts(name, len)), value);
                    }
                }
            }
            Some(())
        }
    }
}
pub struct Sampler {
    previous: Option<u64>,
    start: Instant,
    cpus: u32,
    gpu: Option<Engines>,
}
impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}
impl Sampler {
    pub fn new() -> Self {
        // SAFETY: documented query for all active logical CPUs across groups.
        let cpus = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        let gpu = Engines::open();
        Self {
            previous: ticks(),
            start: Instant::now(),
            cpus,
            gpu,
        }
    }
    pub fn sample(&mut self) -> serde_json::Value {
        self.read().diagnostics()
    }
    fn read(&mut self) -> Sample {
        let now = Instant::now();
        let elapsed = now.duration_since(self.start);
        let current = ticks();
        let cpu = self
            .previous
            .zip(current)
            .and_then(|(a, b)| cpu_percent(a, b, elapsed, self.cpus));
        self.previous = current;
        self.start = now;
        let mut load = Load {
            cpu: cpu.map(|n| (n * 10.).round() as u16),
            ..Default::default()
        };
        if let Some(gpu) = &mut self.gpu {
            gpu.sample(&mut load);
        }
        Sample {
            load,
            at: now,
            interval: elapsed,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalizes_by_time_and_capacity() {
        let second = Duration::from_secs(1);
        assert!((cpu_percent(123, 10_000_123, second, 4).unwrap() - 25.).abs() < 1e-6);
        assert_eq!(cpu_percent(10, 9, second, 1), None);
        assert_eq!(cpu_percent(0, 0, Duration::ZERO, 1), None);
        assert_eq!(cpu_percent(0, 1, second, 0), None);
        assert_eq!(cpu_percent(0, 0, second, 4), Some(0.0));
    }
    #[test]
    fn filters_unknown_and_other_processes() {
        let wide = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        let p = wide("pid_42_");
        for (name, status, v, expected) in [
            ("pid_42_luid", 0, 36., Some(36.)),
            ("pid_42_luid", 1, 0., Some(0.)),
            ("pid_420_luid", 0, 1., None),
            ("pid_42_", 2, 50., None),
            ("pid_42_", 0, f64::NAN, None),
            ("pid_42_", 0, -0.5, None),
            ("pid_42_", 0, 100.1, Some(100.1)),
        ] {
            assert_eq!(valid_engine(&wide(name), &p, status, v), expected);
        }
    }
    #[test]
    fn counter_names_and_sampler_lifecycle() {
        for (name, kind) in [
            ("pid_42_luid_0_eng_0_engtype_VideoDecode#1", "videodecode"),
            ("x_engtype_3D", "3d"),
            ("unknown", ""),
        ] {
            assert_eq!(engine_kind(&name.encode_utf16().collect::<Vec<_>>()), kind);
        }
        let mut sampler = Sampler::default();
        assert!(sampler.sample()["interval_ms"].is_number());
        let slot = Latest::default();
        let guard = start(&slot).unwrap();
        for _ in 0..60 {
            if slot.get(Instant::now()).is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(guard);
        assert!(slot.get(Instant::now()).is_some());
    }
}
