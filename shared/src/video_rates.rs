//! Decoder-counter rates sampled outside the media path.
use crate::video_output::{Snapshot, Throughput};
use std::time::{Duration, Instant};
#[derive(Default)]
pub struct RateSampler {
    previous: Option<(Instant, u64, u64, Option<u64>)>,
}
impl RateSampler {
    /// Sample existing decoder counters from the GUI's existing lifecycle tick.
    /// No averaging from requested FPS/bitrate and no additional media timer.
    pub fn sample(&mut self, now: Instant, report: &Snapshot) -> Option<Throughput> {
        let current = (
            now,
            report.frames_decoded,
            report.frames_presented,
            report.decoder_input_bytes,
        );
        let Some((at, decoded, presented, bytes)) = self.previous else {
            self.previous = Some(current);
            return None;
        };
        let elapsed = now.saturating_duration_since(at);
        if report.frames_decoded < decoded
            || report.frames_presented < presented
            || bytes
                .zip(report.decoder_input_bytes)
                .is_some_and(|(old, new)| new < old)
        {
            self.previous = Some(current);
            return None;
        }
        if elapsed < Duration::from_secs(1) {
            return None;
        }
        self.previous = Some(current);
        let seconds = elapsed.as_secs_f64();
        Some(Throughput {
            decoded_fps: (report.frames_decoded - decoded) as f64 / seconds,
            presentation_fps: (report.frames_presented - presented) as f64 / seconds,
            decoder_input_mbps: bytes
                .zip(report.decoder_input_bytes)
                .map(|(old, new)| (new - old) as f64 * 8. / seconds / 1_000_000.),
        })
    }
}
#[cfg(test)]
mod rate_tests {
    use super::*;
    #[test]
    fn measured_rates_use_successful_decoder_counters_include_stalls_and_reset_safely() {
        let start = Instant::now();
        let mut rates = RateSampler::default();
        let mut report = Snapshot::default();
        assert!(rates.sample(start, &report).is_none());
        report.record_decoder_input(125_000);
        report.frames_decoded = 60;
        report.frames_presented = 58;
        assert!(rates
            .sample(start + Duration::from_millis(999), &report)
            .is_none());
        let measured = rates
            .sample(start + Duration::from_secs(1), &report)
            .unwrap();
        assert_eq!(measured.decoded_fps, 60.);
        assert_eq!(measured.presentation_fps, 58.);
        assert!(measured.decoder_input_mbps.is_none());
        report.record_decoder_input(250_000);
        report.frames_decoded += 120;
        report.frames_presented += 118;
        let measured = rates
            .sample(start + Duration::from_secs(3), &report)
            .unwrap();
        assert_eq!(measured.decoded_fps, 60.);
        assert_eq!(measured.presentation_fps, 59.);
        assert_eq!(measured.decoder_input_mbps, Some(1.));
        let stalled = rates
            .sample(start + Duration::from_secs(4), &report)
            .unwrap();
        assert_eq!(stalled.decoded_fps, 0.);
        assert_eq!(stalled.decoder_input_mbps, Some(0.));
        report.frames_decoded = 0;
        assert!(rates
            .sample(start + Duration::from_secs(5), &report)
            .is_none());
        report.frames_presented = 0;
        assert!(rates
            .sample(start + Duration::from_secs(6), &report)
            .is_none());
        report.decoder_input_bytes = Some(0);
        assert!(rates
            .sample(start + Duration::from_secs(7), &report)
            .is_none());
        report.frames_submitted = u64::MAX;
        report.decoder_input_bytes = Some(u64::MAX);
        report.record_decoder_input(1);
        assert_eq!(report.frames_submitted, u64::MAX);
        assert_eq!(report.decoder_input_bytes, Some(u64::MAX));
    }
}
