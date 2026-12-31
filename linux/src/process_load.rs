//! Process counters only. Missing kernel/driver data remains unknown.
use evoparseq_core::load::{Engine, Latest, Load, SAMPLE_INTERVAL, Sample};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

type Engines = BTreeMap<(String, u64, String), (u64, u64)>;
#[derive(Default)]
pub struct Sampler {
    previous: Option<(Instant, Option<Duration>, Engines)>,
}
fn cpu() -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime initializes a valid timespec on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) } != 0 {
        return None;
    }
    Some(Duration::new(
        time.tv_sec.try_into().ok()?,
        time.tv_nsec.try_into().ok()?,
    ))
}
fn parse(text: &str, out: &mut Engines) {
    let value = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).map(str::trim);
    let Some(id) = value("drm-client-id:").and_then(|v| v.parse::<u64>().ok()) else {
        return;
    };
    let Some(device) = value("drm-pdev:") else {
        return;
    };
    for line in text.lines() {
        let Some((name, time)) = line
            .strip_prefix("drm-engine-")
            .and_then(|l| l.split_once(':'))
        else {
            continue;
        };
        let Some(ns) = time
            .trim()
            .strip_suffix(" ns")
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        let capacity =
            value(&format!("drm-engine-capacity-{name}:")).map_or(Some(1), |v| v.parse().ok());
        if let Some(cap) = capacity.filter(|n| *n > 0) {
            out.insert((device.into(), id, name.into()), (ns, cap));
        }
    }
}
fn engines() -> Engines {
    let mut out = Engines::default();
    for fd in std::fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
    {
        if std::fs::read_link(fd.path()).is_ok_and(|p| p.starts_with("/dev/dri"))
            && let Ok(text) = std::fs::read_to_string(
                std::path::Path::new("/proc/self/fdinfo").join(fd.file_name()),
            )
        {
            parse(&text, &mut out);
        }
    }
    out
}
fn delta(old: &Engines, new: &Engines, interval: Duration) -> [Option<u16>; 7] {
    let mut load = Load::default();
    if interval.is_zero() {
        return load.engines;
    }
    let mut totals = BTreeMap::new();
    for (key, &(n, cap)) in new {
        let Some(&(last, previous)) = old.get(key) else {
            continue;
        };
        if cap != previous || n < last {
            continue;
        }
        let entry = totals.entry((&key.0, &key.2, cap)).or_insert(0u128);
        *entry += u128::from(n - last);
    }
    for ((_, name, cap), elapsed) in totals {
        // A shared video engine cannot be attributed exclusively to decoding.
        let engine = match name.as_str() {
            "render" | "gfx" | "3d" => Engine::Render,
            "compute" => Engine::Compute,
            "copy" | "dma" => Engine::Copy,
            "dec" | "decode" => Engine::Decode,
            "enc" | "encode" => Engine::Encode,
            "video-enhance" => Engine::VideoProcessing,
            _ => Engine::Other,
        };
        let value = (elapsed * 1000 / (interval.as_nanos() * u128::from(cap))).min(1000) as u16;
        load.record_engine(engine, value);
    }
    load.engines
}
impl Sampler {
    pub fn sample(&mut self, now: Instant, latest: &Latest) {
        if self
            .previous
            .as_ref()
            .is_some_and(|(at, _, _)| now.duration_since(*at) < SAMPLE_INTERVAL)
        {
            return;
        }
        let current = cpu();
        let data = engines();
        if let Some((at, old, prior)) = self.previous.take() {
            let interval = now.duration_since(at);
            let cpu = current
                .zip(old)
                .and_then(|(n, o)| n.checked_sub(o))
                .and_then(|elapsed| {
                    let cpus = std::thread::available_parallelism().ok()?.get() as u128;
                    Some(
                        (elapsed.as_nanos() * 1000 / (interval.as_nanos() * cpus)).min(1000) as u16,
                    )
                });
            latest.publish(Sample {
                at: now,
                interval,
                load: Load {
                    cpu,
                    engines: delta(&prior, &data, interval),
                },
            });
        }
        self.previous = Some((now, current, data));
    }
}
#[test]
fn process_samples_handle_shared_engines_and_missing_or_reset_counters() {
    let mut old = Engines::new();
    let mut new = Engines::new();
    let head = "drm-client-id: 7\ndrm-pdev: 0000:00:02.0\ndrm-engine-capacity-video: 2\n";
    parse("drm-engine-video: 15 ns", &mut old);
    assert!(old.is_empty());
    parse(
        &format!("{head}drm-engine-video: 20 ns\ndrm-engine-render: 7 ns\ndrm-engine-dec: 6 ns"),
        &mut old,
    );
    for _ in 0..2 {
        parse(
            &format!(
                "{head}drm-engine-video: 120 ns\ndrm-engine-render: 27 ns\ndrm-engine-dec: 3 ns\ndrm-engine-unknown: bad"
            ),
            &mut new,
        );
    }
    assert_eq!(
        delta(&old, &new, Duration::from_nanos(100)),
        [Some(200), None, None, None, None, None, Some(500)]
    );
    assert_eq!(delta(&old, &new, Duration::ZERO), [None; 7]);
    let mut sampler = Sampler::default();
    let latest = Latest::default();
    let now = Instant::now();
    sampler.sample(now, &latest);
    sampler.sample(now, &latest);
    assert!(latest.get(now).is_none());
    sampler.sample(now + Duration::from_secs(1), &latest);
    assert_eq!(
        latest.get(now + Duration::from_secs(1)).unwrap().interval,
        Duration::from_secs(1)
    );
}
