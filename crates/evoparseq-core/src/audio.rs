//! Bounded audio packet policy, independent of WASAPI and the codec backend.
use crate::protocol::{newer, Channel, Header};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
pub const RATE: u64 = 48000;
pub const PCM_BLOCK: usize = 480;
pub const AAC_SAMPLES: usize = 1024;
pub const MAX_ENCODED: usize = 8192;
/// Local audio-render queue anchor. This aligns application media timestamps;
/// it does not measure speaker/DAC or display scanout latency.
#[derive(Default)]
pub struct Playout {
    // One recovered picture, keyed to its media timestamp. No clock shift.
    catch_up: Option<(u64, std::time::Instant)>,
    anchor: Option<(u64, std::time::Instant, std::time::Instant)>,
    aligned: Option<(i64, std::time::Instant)>,
}
impl Playout {
    pub fn clear(&mut self) {
        self.catch_up = None;
        self.anchor = None;
        self.aligned = None;
    }
    pub fn observe(&mut self, host_us: u64, play_at: std::time::Instant, now: std::time::Instant) {
        self.anchor = Some((host_us, play_at, now));
    }
    #[cfg(any(test, windows, all(target_os = "linux", feature = "linux-client")))]
    pub(crate) fn expedite(&mut self, host_us: u64, now: std::time::Instant) {
        self.catch_up = Some((host_us, now + std::time::Duration::from_millis(8)));
    }
    /// Signed video scheduling offset from the observed audio-render queue,
    /// not physical speaker/display latency or measured scanout synchronization.
    pub fn align(&mut self, host_us: u64, now: std::time::Instant) -> Option<std::time::Instant> {
        let at = self.target(host_us, now);
        self.aligned = at.map(|at| {
            let us = if at >= now {
                at.duration_since(now).as_micros() as i64
            } else {
                -(now.duration_since(at).as_micros() as i64)
            };
            (us, now)
        });
        // Keep the measured offset above intact. A transient audio backlog
        // must not hold a picture for more than one 60 Hz interval.
        let mut limit = now + std::time::Duration::from_millis(16);
        if let Some((stamp, deadline)) = self.catch_up {
            if now >= deadline || stamp == host_us {
                self.catch_up = None;
                if now < deadline {
                    limit = deadline;
                }
            }
        }
        at.map(|target| target.min(limit))
    }
    pub fn alignment_ms(&self, now: std::time::Instant) -> Option<f64> {
        let (us, at) = self.aligned?;
        (now.saturating_duration_since(at) <= std::time::Duration::from_secs(1))
            .then_some(us as f64 / 1000.)
    }
    pub fn target(&self, host_us: u64, now: std::time::Instant) -> Option<std::time::Instant> {
        use std::time::Duration;
        let (host, local, updated) = self.anchor?;
        if now.saturating_duration_since(updated) > Duration::from_secs(1)
            || host.abs_diff(host_us) > 2_000_000
        {
            return None;
        }
        let delta = Duration::from_micros(host.abs_diff(host_us));
        let target = if host_us >= host {
            local.checked_add(delta)?
        } else {
            local.checked_sub(delta)?
        };
        // At the maximum supported 240 FPS, 100 ms uses 24 of the existing
        // 32 compressed-frame slots, leaving bounded room for a receive burst.
        (target <= now + Duration::from_millis(100)).then_some(target)
    }
}
/// GUI-sampled received codec-payload bitrate; no timer on the media path.
#[derive(Default)]
pub struct ReceivedRate {
    previous: Option<(std::time::Instant, u64)>,
    latest: Option<f64>,
}
impl ReceivedRate {
    pub fn sample(&mut self, now: std::time::Instant, bytes: u64) -> Option<f64> {
        if let Some((at, before)) = self.previous {
            if bytes < before {
                self.latest = None;
            } else {
                let elapsed = now.saturating_duration_since(at);
                if elapsed < std::time::Duration::from_secs(1) {
                    return self.latest;
                }
                self.latest = Some((bytes - before) as f64 * 8. / elapsed.as_secs_f64() / 1000.);
            }
        }
        self.previous = Some((now, bytes));
        self.latest
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum Codec {
    Pcm = 0,
    #[default]
    Aac = 1,
}
impl Codec {
    pub const LABELS: [&str; 2] = ["PCM16", "AAC-LC"];
    pub fn from_id(id: u8) -> Result<Self> {
        match id {
            0 => Ok(Self::Pcm),
            1 => Ok(Self::Aac),
            _ => anyhow::bail!("unknown audio codec"),
        }
    }
    pub fn label(self) -> &'static str {
        Self::LABELS[self as usize]
    }
}
pub struct Packet {
    pub codec: Codec,
    pub timestamp_us: u64,
    pub bytes: Vec<u8>,
}
/// Codec-sized capture blocks with source timestamps. WASAPI packet boundaries
/// are not AAC frame boundaries; silence uses the same path and clock.
pub struct CaptureBlocks {
    codec: Codec,
    pending: Vec<u8>,
    origin: Option<u64>,
}
impl CaptureBlocks {
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            pending: Vec::with_capacity(AAC_SAMPLES * 4),
            origin: None,
        }
    }
    pub fn clear(&mut self) {
        self.pending.clear();
        self.origin = None;
    }
    pub fn feed(
        &mut self,
        bytes: &[u8],
        timestamp_100ns: u64,
        mut emit: impl FnMut(&[u8], u64) -> Result<()>,
    ) -> Result<()> {
        ensure!(bytes.len().is_multiple_of(4), "unaligned capture PCM");
        if self.codec == Codec::Pcm {
            for (i, chunk) in bytes.chunks(PCM_BLOCK).enumerate() {
                emit(
                    chunk,
                    timestamp_100ns + i as u64 * (PCM_BLOCK as u64 / 4) * 10_000_000 / RATE,
                )?;
            }
            return Ok(());
        }
        let mut offset = 0;
        while offset < bytes.len() {
            if self.pending.is_empty() {
                self.origin = Some(timestamp_100ns + (offset as u64 / 4) * 10_000_000 / RATE);
            }
            let count = (AAC_SAMPLES * 4 - self.pending.len()).min(bytes.len() - offset);
            self.pending
                .extend_from_slice(&bytes[offset..offset + count]);
            offset += count;
            if self.pending.len() == AAC_SAMPLES * 4 {
                let result = emit(&self.pending, self.origin.take().unwrap());
                self.pending.clear();
                result?;
            }
        }
        Ok(())
    }
}
impl Packet {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.timestamp_us > 0 && self.timestamp_us <= i64::MAX as u64 / 10,
            "invalid audio timestamp"
        );
        ensure!(
            match self.codec {
                Codec::Pcm =>
                    !self.bytes.is_empty()
                        && self.bytes.len() <= PCM_BLOCK
                        && self.bytes.len().is_multiple_of(4),
                Codec::Aac => !self.bytes.is_empty() && self.bytes.len() <= MAX_ENCODED,
            },
            "invalid audio payload"
        );
        Ok(())
    }
}
#[derive(Default)]
pub struct Assembly {
    codec: Codec,
    frame: Option<u32>,
    timestamp: u64,
    started: u64,
    parts: u16,
    fragments: Vec<Option<Vec<u8>>>,
    bytes: usize,
    received: usize,
}
impl Assembly {
    pub fn push(&mut self, h: Header, payload: &[u8], now: u64) -> Result<Option<Packet>> {
        ensure!(
            h.channel == Channel::Audio
                && h.parts > 0
                && h.parts <= 16
                && h.part < h.parts
                && !h.keyframe
                && h.timestamp_us > 0
                && h.generation <= 1,
            "invalid audio fragment"
        );
        if self
            .frame
            .is_some_and(|frame| h.frame != frame && !newer(h.frame, frame))
        {
            return Ok(None);
        }
        if self.frame != Some(h.frame) {
            self.frame = Some(h.frame);
            self.timestamp = h.timestamp_us;
            self.codec = Codec::from_id(h.generation as u8)?;
            self.started = now;
            self.parts = h.parts;
            self.fragments.clear();
            self.fragments.resize_with(h.parts as usize, || None);
            self.bytes = 0;
            self.received = 0;
        }
        if self.fragments.is_empty() || now.saturating_sub(self.started) > 60_000 {
            self.fragments.clear();
            return Ok(None);
        }
        ensure!(
            self.timestamp == h.timestamp_us
                && self.parts == h.parts
                && self.codec as u32 == h.generation,
            "inconsistent audio frame"
        );
        let slot = &mut self.fragments[h.part as usize];
        if slot.is_some() {
            return Ok(None);
        }
        ensure!(
            !payload.is_empty() && self.bytes + payload.len() <= MAX_ENCODED,
            "oversized audio frame"
        );
        *slot = Some(payload.to_vec());
        self.bytes += payload.len();
        self.received += 1;
        if self.received != self.parts as usize {
            return Ok(None);
        }
        let bytes = if self.parts == 1 {
            self.fragments[0].take().unwrap()
        } else {
            let mut bytes = Vec::with_capacity(self.bytes);
            for fragment in &mut self.fragments {
                bytes.extend(fragment.take().unwrap());
            }
            bytes
        };
        self.fragments.clear();
        let packet = Packet {
            codec: self.codec,
            timestamp_us: self.timestamp,
            bytes,
        };
        packet.validate()?;
        Ok(Some(packet))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    fn header(frame: u32, part: u16, parts: u16) -> Header {
        Header {
            channel: Channel::Audio,
            keyframe: false,
            sequence: frame,
            frame,
            part,
            parts,
            timestamp_us: 1_000_000,
            generation: 1,
            budget_10ms: 0,
        }
    }
    #[test]
    fn arbitrary_capture_packets_keep_aac_block_samples_and_their_first_timestamp() {
        let mut blocks = CaptureBlocks::new(Codec::Aac);
        let mut outputs = Vec::new();
        let mut samples = 0;
        for frames in [120, 480, 600, 848] {
            let timestamp = 1_000_000 + samples * 10_000_000 / RATE;
            let bytes = vec![5; frames * 4];
            blocks
                .feed(&bytes, timestamp, |b, t| {
                    outputs.push((b.to_vec(), t));
                    Ok(())
                })
                .unwrap();
            samples += frames as u64;
        }
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0], (vec![5; 4096], 1_000_000));
        assert_eq!(outputs[1].1, 1_000_000 + 1024 * 10_000_000 / RATE);
        assert!(blocks.pending.is_empty());
        blocks
            .feed(&[0; 400], 2_000_000, |_, _| panic!("incomplete"))
            .unwrap();
        blocks.clear();
        blocks
            .feed(&[0; 4096], 3_000_000, |b, t| {
                assert_eq!(t, 3_000_000);
                assert!(b.iter().all(|v| *v == 0));
                Ok(())
            })
            .unwrap();
        assert!(blocks.feed(&[0; 3], 1, |_, _| Ok(())).is_err());
        let mut pcm = CaptureBlocks::new(Codec::Pcm);
        let mut packets = Vec::new();
        pcm.feed(&[0; 1000], 10_000, |b, t| {
            packets.push((b.len(), t));
            Ok(())
        })
        .unwrap();
        assert_eq!(packets, [(480, 10_000), (480, 35_000), (40, 60_000)]);
    }
    #[test]
    fn formats_fragments_replays_and_missing_packets_remain_bounded() {
        for codec in [Codec::Pcm, Codec::Aac] {
            assert_eq!(Codec::from_id(codec as u8).unwrap(), codec);
            assert!(!codec.label().is_empty());
        }
        assert!(Codec::from_id(2).is_err());
        for bytes in [vec![], vec![0; 481], vec![0; 3]] {
            assert!(Packet {
                codec: Codec::Pcm,
                timestamp_us: 1,
                bytes
            }
            .validate()
            .is_err());
        }
        for timestamp_us in [0, u64::MAX] {
            assert!(Packet {
                codec: Codec::Aac,
                timestamp_us,
                bytes: vec![1]
            }
            .validate()
            .is_err());
        }
        let mut a = Assembly::default();
        let bytes = vec![7; MAX_ENCODED];
        let fragments: Vec<_> = bytes.chunks(544).collect();
        let mut result = None;
        for part in (0..fragments.len()).rev() {
            let h = header(10, part as u16, fragments.len() as u16);
            let mut wire = Vec::new();
            h.encode(fragments[part], &mut wire).unwrap();
            assert!(wire.len() <= 576);
            let (h, p) = Header::decode(&wire).unwrap();
            let frame = a.push(h, p, 1).unwrap();
            if frame.is_some() {
                result = frame;
            }
        }
        assert_eq!(result.unwrap().bytes, bytes);
        assert!(a
            .push(header(10, 0, fragments.len() as u16), fragments[0], 2)
            .unwrap()
            .is_none());
        assert!(a.push(header(9, 0, 1), b"x", 3).unwrap().is_none());
        a.push(header(11, 0, 2), b"first", 10).unwrap();
        assert!(a
            .push(header(11, 0, 2), b"duplicate", 11)
            .unwrap()
            .is_none());
        assert!(a.push(header(11, 1, 2), b"late", 60_011).unwrap().is_none());
        assert!(a.fragments.is_empty());
        let mut wrong = header(12, 0, 1);
        wrong.generation = 3;
        assert!(a.push(wrong, b"x", 70_000).is_err());
        assert!(a.push(header(12, 0, 17), b"x", 70_000).is_err());
        a.push(header(12, 0, 2), &bytes, 70_001).unwrap();
        assert!(a.push(header(12, 1, 2), b"x", 70_002).is_err());
        let mut pcm = header(13, 0, 1);
        pcm.generation = 0;
        assert_eq!(
            a.push(pcm, &[0; 480], 80_000).unwrap().unwrap().codec,
            Codec::Pcm
        );
        assert!(a.push(header(14, 0, 2), b"x", 90_000).unwrap().is_none());
        assert!(a
            .push(
                Header {
                    timestamp_us: 2,
                    ..header(14, 1, 2)
                },
                b"y",
                90_001
            )
            .is_err());
        assert_eq!(
            a.push(header(15, 0, 1), b"next", 100_000)
                .unwrap()
                .unwrap()
                .bytes,
            b"next"
        );
    }
    #[test]
    fn audio_anchor_preserves_media_offset_and_expires_without_inventing_clock_sync() {
        let now = Instant::now();
        let mut clock = Playout::default();
        assert!(clock.target(100, now).is_none());
        clock.observe(1_000_000, now + Duration::from_millis(30), now);
        assert_eq!(
            clock.target(1_010_000, now),
            Some(now + Duration::from_millis(40))
        );
        assert_eq!(
            clock.target(990_000, now),
            Some(now + Duration::from_millis(20))
        );
        assert!(clock.target(1_500_000, now).is_none());
        assert!(clock.target(0, now + Duration::from_secs(2)).is_none());
        assert!(clock.target(u64::MAX, now).is_none());
        clock.clear();
        assert!(clock.target(1_000_000, now).is_none());
    }
}

#[cfg(test)]
mod measurement_tests {
    use super::*;
    use std::time::{Duration, Instant};
    #[test]
    fn late_picture_keeps_audio_anchor_and_cannot_expedite_its_successor() {
        let now = Instant::now();
        let mut clock = Playout::default();
        clock.observe(1000, now + Duration::from_millis(24), now);
        clock.expedite(1000, now);
        assert_eq!(clock.align(999, now), Some(now + Duration::from_millis(16)));
        assert_eq!(clock.align(1000, now), Some(now + Duration::from_millis(8)));
        assert_eq!(clock.alignment_ms(now), Some(24.));
        assert_eq!(
            clock.align(1001, now),
            Some(now + Duration::from_millis(16))
        );
        clock.expedite(1002, now);
        assert_eq!(
            clock.align(1003, now),
            Some(now + Duration::from_millis(16))
        );
        let later = now + Duration::from_millis(8);
        assert_eq!(
            clock.align(1002, later),
            Some(later + Duration::from_millis(16))
        );
        clock.expedite(1004, now);
        clock.clear();
        assert_eq!(clock.align(1004, now), None);
    }
    #[test]
    fn long_audio_backlog_caps_only_the_video_schedule() {
        let now = Instant::now();
        let mut clock = Playout::default();
        clock.observe(1_000_000, now + Duration::from_millis(90), now);
        assert_eq!(
            clock.align(1_000_000, now),
            Some(now + Duration::from_millis(16))
        );
        assert_eq!(clock.alignment_ms(now), Some(90.));
        assert_eq!(
            clock.align(920_000, now),
            Some(now + Duration::from_millis(10))
        );
        assert_eq!(
            clock.align(900_000, now),
            now.checked_sub(Duration::from_millis(10))
        );
        assert!(clock.align(1_500_000, now).is_none());
    }
    #[test]
    fn alignment_is_a_signed_queue_estimate_and_expires_or_clears() {
        let now = Instant::now();
        let mut playout = Playout::default();
        assert!(playout.align(1, now).is_none());
        assert!(playout.alignment_ms(now).is_none());
        playout.observe(1_000_000, now + Duration::from_millis(20), now);
        assert!(playout.align(1_010_000, now).is_some());
        assert_eq!(playout.alignment_ms(now), Some(30.));
        playout.align(970_000, now);
        assert_eq!(playout.alignment_ms(now), Some(-10.));
        assert!(playout.alignment_ms(now + Duration::from_secs(2)).is_none());
        playout.clear();
        assert!(playout.alignment_ms(now).is_none());
        let mut rate = ReceivedRate::default();
        assert!(rate.sample(now, 0).is_none());
        assert!(rate
            .sample(now + Duration::from_millis(500), 8000)
            .is_none());
        assert_eq!(rate.sample(now + Duration::from_secs(1), 16000), Some(128.));
        assert_eq!(
            rate.sample(now + Duration::from_millis(1500), 16000),
            Some(128.)
        );
        assert_eq!(rate.sample(now + Duration::from_secs(2), 16000), Some(0.));
        assert!(rate.sample(now + Duration::from_secs(3), 0).is_none());
    }
}
