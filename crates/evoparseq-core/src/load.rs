//! Session-scoped process counters. The wire contains only tenths of a percent.
//! Each slot is the busiest matching engine across adapters, never a sum.
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const FRESH_FOR: Duration = Duration::from_secs(3);

// Stable wire order. Native engine names are interpreted by their own adapter.
#[derive(Clone, Copy)]
pub enum Engine {
    Render,
    Compute,
    Copy,
    Decode,
    Encode,
    VideoProcessing,
    Other,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Load {
    #[serde(rename = "c")]
    pub cpu: Option<u16>,
    #[serde(rename = "g")]
    pub engines: [Option<u16>; 7],
}

impl Load {
    pub fn gpu(&self) -> Option<u16> {
        self.engines
            .iter()
            .flatten()
            .copied()
            .filter(|v| *v <= 1000)
            .max()
    }
    #[cfg(any(windows, test))]
    pub(crate) fn record(&mut self, kind: &str, percent: f64) {
        if !percent.is_finite() || percent < 0.0 {
            return;
        }
        let engine = match kind {
            "3d" => Engine::Render,
            "compute" => Engine::Compute,
            "copy" => Engine::Copy,
            "videodecode" => Engine::Decode,
            "videoencode" => Engine::Encode,
            "videoprocessing" => Engine::VideoProcessing,
            _ => Engine::Other,
        };
        self.record_engine(engine, (percent.min(100.0) * 10.).round() as u16);
    }

    pub fn record_engine(&mut self, engine: Engine, tenths: u16) {
        let slot = &mut self.engines[engine as usize];
        *slot = Some(slot.unwrap_or_default().max(tenths.min(1000)));
    }
}

#[derive(Clone, Copy)]
pub struct Sample {
    pub load: Load,
    pub interval: Duration,
    pub at: Instant,
}
impl Sample {
    pub fn diagnostics(self) -> serde_json::Value {
        let pct = |v: Option<u16>| v.map(|n| f64::from(n) / 10.);
        serde_json::json!({"interval_ms":self.interval.as_millis(),"cpu_process_pct":pct(self.load.cpu),"gpu_process_busiest_engine_pct":pct(self.load.gpu()),"gpu_process_video_decode_pct":pct(self.load.engines[Engine::Decode as usize])})
    }
}

#[derive(Default, Clone)]
pub struct Latest(Arc<Mutex<Option<Sample>>>);
impl Latest {
    pub fn get(&self, now: Instant) -> Option<Sample> {
        self.0
            .lock()
            .ok()?
            .filter(|s| now.saturating_duration_since(s.at) < FRESH_FOR)
    }
    #[cfg(any(windows, test, all(target_os = "linux", feature = "linux-client")))]
    pub fn publish(&self, sample: Sample) {
        *self.0.lock().unwrap() = Some(sample);
    }
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn take(&self) -> Option<Load> {
        let sample = self.0.lock().ok()?.take()?;
        (sample.at.elapsed() < FRESH_FOR).then_some(sample.load)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wire_slots_preserve_peak_and_distinguish_zero_from_absent() {
        let mut load = Load::default();
        for (i, engine) in [
            Engine::Render,
            Engine::Compute,
            Engine::Copy,
            Engine::Decode,
            Engine::Encode,
            Engine::VideoProcessing,
            Engine::Other,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(load.engines[i], None);
            load.record_engine(engine, i as u16 * 200);
            load.record_engine(engine, 0);
        }
        assert_eq!(
            load.engines,
            [
                Some(0),
                Some(200),
                Some(400),
                Some(600),
                Some(800),
                Some(1000),
                Some(1000)
            ]
        );
    }
    #[test]
    fn peaks_are_independent_and_missing_is_not_zero() {
        let mut load = Load::default();
        assert_eq!(load.gpu(), None);
        for (i, kind) in [
            "3d",
            "compute",
            "copy",
            "videodecode",
            "videoencode",
            "videoprocessing",
            "unknown",
        ]
        .into_iter()
        .enumerate()
        {
            load.record(kind, i as f64 * 10.);
            load.record(kind, 0.);
            assert_eq!(load.engines[i], Some(i as u16 * 100));
        }
        assert_eq!(load.gpu(), Some(600));
        load.engines[6] = Some(1001);
        assert_eq!(load.gpu(), Some(500));
        load.record("compute", 100.1);
        load.record("copy", f64::INFINITY);
        load.record("copy", -3.);
        assert_eq!(load.gpu(), Some(1000));
        assert_eq!(load.engines[2], Some(200));
    }
    #[test]
    fn freshness_and_one_shot_delivery() {
        let slot = Latest::default();
        let at = Instant::now();
        assert!(slot.get(at).is_none());
        let mut sample = Sample {
            at,
            interval: Duration::from_secs(1),
            load: Load::default(),
        };
        assert!(sample.diagnostics()["cpu_process_pct"].is_null());
        sample.load.cpu = Some(15);
        assert!(sample.diagnostics()["gpu_process_video_decode_pct"].is_null());
        sample.load.record("videodecode", 2.4);
        sample.load.record("compute", 3.7);
        slot.publish(sample);
        let log = slot.get(at).unwrap().diagnostics();
        assert_eq!(log["interval_ms"], 1000);
        assert_eq!(log["cpu_process_pct"], 1.5);
        assert_eq!(log["gpu_process_video_decode_pct"], 2.4);
        assert_eq!(log["gpu_process_busiest_engine_pct"], 3.7);
        assert!(slot.get(at + Duration::from_secs(3)).is_none());
        assert_eq!(slot.take(), Some(sample.load));
        assert_eq!(slot.take(), None);
    }
}
