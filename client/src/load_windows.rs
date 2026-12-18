//! Windows process counters. Called on the bounded log writer, never by the decoder.
use serde_json::{json, Value};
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
        && (0.0..=100.0).contains(&value))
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
    fn sample(&mut self) -> Option<f64> {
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
            let mut peak = None::<f64>;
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
                    peak = Some(peak.unwrap_or(0.0).max(value));
                }
            }
            peak
        }
    }
}
pub(crate) struct Sampler {
    previous: Option<u64>,
    start: Instant,
    cpus: u32,
    gpu: Option<Engines>,
}
impl Sampler {
    pub(crate) fn new() -> Self {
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
    pub(crate) fn sample(&mut self) -> Value {
        let now = Instant::now();
        let elapsed = now.duration_since(self.start);
        let current = ticks();
        let cpu = self
            .previous
            .zip(current)
            .and_then(|(a, b)| cpu_percent(a, b, elapsed, self.cpus));
        self.previous = current;
        self.start = now;
        let gpu = self.gpu.as_mut().and_then(Engines::sample);
        json!({"interval_ms":elapsed.as_millis(),"cpu_process_pct":cpu,"gpu_process_busiest_engine_pct":gpu})
    }
}
pub(super) fn enrich(entry: &mut Value) {
    thread_local! {static STATE:std::cell::RefCell<Option<Sampler>>=const{std::cell::RefCell::new(None)};}
    let event = entry["event"].as_str().unwrap_or_default();
    if event == "logging_disabled" {
        STATE.with_borrow_mut(|s| *s = None);
        return;
    }
    if event != "decoder_sample" {
        return;
    }
    let usage = STATE.with_borrow_mut(|slot| {
        if let Some(s) = slot {
            if s.start.elapsed() <= Duration::from_secs(3) {
                return s.sample();
            }
        }
        *slot = Some(Sampler::new());
        Value::Null
    });
    entry["details"]["process_load"] = usage;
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
        ] {
            assert_eq!(valid_engine(&wide(name), &p, status, v), expected);
        }
    }
    #[test]
    fn logger_resets_between_runs() {
        let mut entry = json!({"event":"decoder_sample","details":{}});
        enrich(&mut entry);
        assert!(entry["details"]["process_load"].is_null());
        enrich(&mut entry);
        let v = &entry["details"]["process_load"];
        assert_eq!(v.as_object().unwrap().len(), 3);
        assert!(v["interval_ms"].is_number());
        enrich(&mut json!({"event":"logging_disabled"}));
        enrich(&mut entry);
        assert!(entry["details"]["process_load"].is_null());
    }
}
