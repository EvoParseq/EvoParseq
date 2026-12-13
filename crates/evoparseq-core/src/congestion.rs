//! Experimental EvoParseq ACK/delay controller, not an implementation of QUIC
//! or a claim of optimal latency/fairness. All clocks are sender-local.
use crate::{protocol::newer, recovery::Ack};
use anyhow::{ensure, Result};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug)]
pub struct Feedback {
    pub ack: Ack,
    pub delay_us: u32,
    pub request_idr: bool,
}
impl Feedback {
    pub fn encode(self) -> Result<Vec<u8>> {
        ensure!(self.delay_us <= 100_000, "invalid ACK delay");
        let sequence = self
            .ack
            .newest
            .ok_or_else(|| anyhow::anyhow!("empty ACK report"))?;
        let mut bytes = vec![2, u8::from(self.request_idr)];
        bytes.extend_from_slice(&sequence.to_be_bytes());
        bytes.extend_from_slice(&self.ack.previous.to_be_bytes());
        bytes.extend_from_slice(&self.delay_us.to_be_bytes());
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() == 18 && bytes[0] == 2 && bytes[1] <= 1,
            "invalid ACK report"
        );
        let report = Self {
            ack: Ack {
                newest: Some(u32::from_be_bytes(bytes[2..6].try_into()?)),
                previous: u64::from_be_bytes(bytes[6..14].try_into()?),
            },
            delay_us: u32::from_be_bytes(bytes[14..18].try_into()?),
            request_idr: bytes[1] != 0,
        };
        ensure!(report.delay_us <= 100_000, "invalid ACK delay");
        Ok(report)
    }
}
struct Sent {
    sequence: u32,
    at: u64,
    missing: bool,
}
pub struct Controller {
    cap: u32,
    rate: u32,
    min: u32,
    pending: VecDeque<Sent>,
    last_sent: Option<u32>,
    min_rtt: Option<u64>,
    rtt: u64,
    variation: u64,
    baseline_at: u64,
    feedback_deadline: Option<u64>,
    last_update: u64,
    pressure: bool,
}
impl Controller {
    pub fn new(cap: u32, now: u64) -> Result<Self> {
        ensure!(
            (100_000..=200_000_000).contains(&cap),
            "invalid congestion bitrate cap"
        );
        Ok(Self {
            cap,
            rate: cap.min(5_000_000),
            min: (cap / 20).max(100_000),
            pending: VecDeque::with_capacity(512),
            last_sent: None,
            min_rtt: None,
            rtt: 50_000,
            variation: 0,
            baseline_at: now,
            feedback_deadline: None,
            last_update: now,
            pressure: false,
        })
    }
    pub fn bitrate(&self) -> u32 {
        self.rate
    }
    pub fn set_cap(&mut self, cap: u32) -> Result<()> {
        ensure!(
            (100_000..=200_000_000).contains(&cap),
            "invalid congestion bitrate cap"
        );
        self.cap = cap;
        self.min = (cap / 20).max(100_000);
        self.rate = self.rate.clamp(self.min, self.cap);
        Ok(())
    }
    pub fn wire_budget(&self) -> u64 {
        u64::from(self.rate) * 12 / 10
    }
    pub fn rtt_us(&self) -> Option<u64> {
        self.min_rtt.map(|_| self.rtt)
    }
    pub fn jitter_us(&self) -> Option<u64> {
        self.min_rtt.map(|_| self.variation)
    }
    pub fn sent(&mut self, sequence: u32, bytes: usize, now: u64) -> Result<()> {
        ensure!(bytes > 0 && bytes <= 1500, "invalid accounted packet size");
        ensure!(
            self.last_sent.is_none_or(|last| newer(sequence, last)),
            "packet sequence reuse"
        );
        // Grow only as needed, up to 768 KiB of records on 64-bit targets.
        // History eviction is missing telemetry, never congestion evidence.
        if self.pending.len() == 32768 {
            self.pending.pop_front();
        }
        self.pending.push_back(Sent {
            sequence,
            at: now,
            missing: false,
        });
        self.last_sent = Some(sequence);
        self.feedback_deadline
            .get_or_insert(now.saturating_add(500_000));
        Ok(())
    }
    pub fn feedback(&mut self, report: Feedback, now: u64) -> Result<()> {
        let sequence = report
            .ack
            .newest
            .ok_or_else(|| anyhow::anyhow!("empty ACK"))?;
        ensure!(
            self.last_sent.is_some_and(|last| !newer(sequence, last)),
            "ACK refers to unsent packet"
        );
        let mut sample = None;
        let mut delivered = false;
        let mut pressure = false;
        self.pending.retain_mut(|packet| {
            if report.ack.contains(packet.sequence) {
                delivered = true;
                if packet.sequence == sequence && now >= packet.at {
                    let raw = now - packet.at;
                    sample = Some(
                        raw.saturating_sub(u64::from(report.delay_us).min(raw))
                            .max(100),
                    );
                }
                return false;
            }
            // This is unacknowledged pressure, not definitive packet-loss
            // telemetry: ACK reports themselves may be lost or reordered.
            if newer(sequence, packet.sequence)
                && sequence.wrapping_sub(packet.sequence) > 64
                && now.saturating_sub(packet.at) > self.rtt.saturating_mul(3).max(50_000)
            {
                pressure |= packet.missing;
                return false;
            }
            if newer(sequence, packet.sequence) && sequence.wrapping_sub(packet.sequence) <= 64 {
                packet.missing = true;
            }
            true
        });
        if !delivered {
            return Ok(());
        }
        // Old holes in the ACK bitmap do not imply an ongoing outage.
        self.feedback_deadline = self
            .pending
            .back()
            .filter(|packet| newer(packet.sequence, sequence))
            .map(|_| now.saturating_add(500_000));
        self.pressure |= pressure;
        if let Some(sample) = sample {
            if self.min_rtt.is_none() || now.saturating_sub(self.baseline_at) > 10_000_000 {
                self.min_rtt = Some(sample);
                self.baseline_at = now;
                self.rtt = sample;
                self.variation = 0;
            } else {
                self.min_rtt = Some(self.min_rtt.unwrap().min(sample));
                self.variation = self
                    .variation
                    .saturating_mul(3)
                    .saturating_add(sample.abs_diff(self.rtt))
                    / 4;
                self.rtt = self.rtt.saturating_mul(7).saturating_add(sample) / 8;
            }
        }
        if now.saturating_sub(self.last_update) >= 200_000 {
            let queued = self.min_rtt.is_some_and(|base| {
                self.rtt
                    > base
                        .saturating_add((base / 4).max(5_000).max((self.variation / 4).min(10_000)))
            });
            self.rate = if self.pressure {
                (u64::from(self.rate) * 7 / 10) as u32
            } else if queued {
                (u64::from(self.rate) * 85 / 100) as u32
            } else {
                self.rate.saturating_add((self.rate / 10).max(100_000))
            };
            self.rate = self.rate.clamp(self.min, self.cap);
            self.last_update = now;
            self.pressure = false;
        }
        Ok(())
    }
    pub fn tick(&mut self, now: u64) {
        if self
            .feedback_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            // Only a new transmission can arm another timeout. Otherwise
            // an idle desktop would keep waking and halving the bitrate.
            self.feedback_deadline = None;
            self.rate = (self.rate / 2).max(self.min);
            self.last_update = now;
        }
    }
    pub fn next_tick_us(&self) -> Option<u64> {
        self.feedback_deadline
    }
}
/// A bounded serialization/recovery budget for this access unit. Impossible
/// frame/rate combinations fail explicitly instead of an endless IDR loop.
pub fn frame_budget_10ms(
    bytes: usize,
    payload: usize,
    wire_bitrate: u64,
    rtt_us: u64,
) -> Result<u8> {
    ensure!(
        bytes > 0
            && bytes <= crate::protocol::MAX_FRAME
            && (544..=1068).contains(&payload)
            && wire_bitrate >= 100_000,
        "invalid frame budget inputs"
    );
    let packets = bytes.div_ceil(payload);
    let accounted = bytes as u64 + packets as u64 * (crate::protocol::HEADER as u64 + 64);
    let serialize = accounted.saturating_mul(8_000_000).div_ceil(wire_bitrate);
    let budget = serialize
        .saturating_add(rtt_us.saturating_mul(2))
        .saturating_add(50_000)
        .max(100_000);
    ensure!(
        budget <= 1_000_000,
        "encoded frame cannot fit the bounded latency budget at this bitrate"
    );
    Ok(budget.div_ceil(10_000) as u8)
}

/// A frame may predate an asynchronous bitrate reduction. Drop it for recovery
/// instead of ending the session; fail only on an impossible operator cap.
pub fn adaptive_frame_budget(
    bytes: usize,
    payload: usize,
    current: u64,
    cap: u64,
    rtt: u64,
) -> Result<Option<u8>> {
    frame_budget_10ms(bytes, payload, cap, 0)?;
    ensure!(
        current >= 100_000 && current <= cap,
        "invalid adaptive wire rate"
    );
    Ok(frame_budget_10ms(bytes, payload, current, rtt).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn report(sequence: u32) -> Feedback {
        Feedback {
            ack: Ack {
                newest: Some(sequence),
                previous: u64::MAX,
            },
            delay_us: 0,
            request_idr: false,
        }
    }
    #[test]
    fn reports_are_bounded_versioned_and_do_not_accept_fabricated_acks() {
        let f = report(7);
        let bytes = f.encode().unwrap();
        let decoded = Feedback::decode(&bytes).unwrap();
        assert_eq!(decoded.ack.newest, Some(7));
        assert_eq!(decoded.ack.previous, u64::MAX);
        for size in 0..18 {
            assert!(Feedback::decode(&bytes[..size]).is_err());
        }
        for at in [0, 1] {
            let mut bad = bytes.clone();
            bad[at] = 255;
            assert!(Feedback::decode(&bad).is_err());
        }
        assert!(Feedback {
            delay_us: 100_001,
            ..f
        }
        .encode()
        .is_err());
        let mut bad = bytes;
        bad[14..18].copy_from_slice(&100_001u32.to_be_bytes());
        assert!(Feedback::decode(&bad).is_err());
        assert!(Feedback {
            ack: Ack::default(),
            ..f
        }
        .encode()
        .is_err());
        let mut c = Controller::new(20_000_000, 0).unwrap();
        assert!(c.feedback(f, 1).is_err());
        assert!(c.sent(0, 0, 0).is_err());
        assert!(c.sent(0, 1501, 0).is_err());
        c.sent(0, 1000, 0).unwrap();
        assert!(c.sent(0, 1000, 1).is_err());
        assert!(c.feedback(report(1), 10_000).is_err());
        assert!(c
            .feedback(
                Feedback {
                    ack: Ack::default(),
                    ..f
                },
                10_000
            )
            .is_err());
    }
    #[test]
    fn delay_pressure_and_missing_feedback_reduce_rate_while_clean_acks_recover() {
        let mut c = Controller::new(20_000_000, 0).unwrap();
        assert_eq!(c.bitrate(), 5_000_000);
        assert_eq!(c.rtt_us(), None);
        assert_eq!(c.wire_budget(), 6_000_000);
        c.sent(0, 1000, 0).unwrap();
        c.feedback(report(0), 10_000).unwrap();
        assert_eq!(c.rtt_us(), Some(10_000));
        c.sent(1, 1000, 200_000).unwrap();
        c.feedback(report(1), 210_000).unwrap();
        let grown = c.bitrate();
        assert!(grown > 5_000_000);
        c.sent(2, 1000, 300_000).unwrap();
        c.feedback(report(2), 500_000).unwrap();
        assert!(c.bitrate() < grown);
        assert_eq!(c.jitter_us(), Some(47_500));
        c.sent(3, 1000, 600_000).unwrap();
        let before = c.bitrate();
        c.tick(1_100_000);
        assert!(c.bitrate() < before);
        for time in 2..20 {
            let at = time * 1_000_000;
            c.sent(time as u32 + 2, 1000, at - 500_000).unwrap();
            c.tick(at);
        }
        assert_eq!(c.bitrate(), 1_000_000);
        c.feedback(report(21), 20_000_000).unwrap();
        assert!(c.bitrate() > 1_000_000);
        let before = c.bitrate();
        c.feedback(report(21), 21_000_000).unwrap();
        assert_eq!(c.bitrate(), before); // duplicate feedback cannot ramp rate
        for seq in 22..548 {
            c.sent(seq, 1000, 22_000_000).unwrap();
        }
        assert_eq!(c.pending.len(), 526);
        c.feedback(report(547), 23_000_000).unwrap();
        assert!(c.bitrate() <= before); // the RTT-inflation signal still applies
        assert!(Controller::new(0, 0).is_err());
        assert!(Controller::new(200_000_001, 0).is_err());
    }
    #[test]
    fn idle_desktop_neither_lowers_rate_repeatedly_nor_inherits_an_expired_timer() {
        let mut c = Controller::new(20_000_000, 0).unwrap();
        c.sent(0, 1000, 10_000_000).unwrap();
        assert_eq!(c.next_tick_us(), Some(10_500_000));
        c.tick(10_499_999);
        assert_eq!(c.bitrate(), 5_000_000);
        c.tick(10_500_000);
        assert_eq!(c.next_tick_us(), None);
        c.tick(25_000_000);
        assert_eq!(c.bitrate(), 2_500_000);
        c.sent(1, 1000, 25_000_000).unwrap();
        c.sent(2, 1000, 25_000_001).unwrap();
        c.feedback(report(1), 25_001_000).unwrap();
        assert_eq!(c.next_tick_us(), Some(25_501_000));
        c.sent(3, 1000, 25_002_000).unwrap();
        let mut ack = report(3);
        ack.ack.previous = 0;
        c.feedback(ack, 25_005_000).unwrap();
        assert_eq!(c.pending.len(), 1);
        assert_eq!(c.next_tick_us(), None);
    }
    #[test]
    fn packet_wrap_and_receiver_ack_delay_use_no_cross_machine_clock() {
        let mut c = Controller::new(100_000, 0).unwrap();
        c.sent(u32::MAX, 500, 0).unwrap();
        c.sent(0, 500, 1).unwrap();
        c.feedback(
            Feedback {
                delay_us: 9000,
                ..report(0)
            },
            10_001,
        )
        .unwrap();
        assert_eq!(c.rtt_us(), Some(1000));
        assert_eq!(c.bitrate(), 100_000);
        assert!(c.feedback(report(1), 20_000).is_err());
        c.tick(2_000_000);
        assert_eq!(c.bitrate(), 100_000); // no in-flight data, no idle backoff
    }
    #[test]
    fn ack_window_gaps_and_history_eviction_are_not_fabricated_pressure() {
        let mut c = Controller::new(200_000_000, 0).unwrap();
        for sequence in 0..40_000 {
            c.sent(sequence, 1164, 0).unwrap();
        }
        assert_eq!(c.pending.len(), 32768);
        c.feedback(report(39_999), 200_000).unwrap();
        assert!(c.bitrate() > 5_000_000);
        let mut c = Controller::new(20_000_000, 0).unwrap();
        for sequence in 0..3 {
            c.sent(sequence, 1000, 0).unwrap();
        }
        c.feedback(
            Feedback {
                ack: Ack {
                    newest: Some(2),
                    previous: 2,
                },
                ..report(2)
            },
            10_000,
        )
        .unwrap();
        assert!(c.pending.front().unwrap().missing);
        c.sent(70, 1000, 200_000).unwrap();
        c.feedback(report(70), 210_000).unwrap();
        assert!(c.bitrate() < 5_000_000); // earlier report actually omitted packet 1
    }
    #[test]
    fn adaptive_rate_reduction_drops_stale_idr_without_ending_the_session() {
        assert!(
            adaptive_frame_budget(200_000, 1068, 1_200_000, 24_000_000, 20_000)
                .unwrap()
                .is_none()
        );
        assert!(
            adaptive_frame_budget(200_000, 1068, 6_000_000, 24_000_000, 20_000)
                .unwrap()
                .is_some()
        );
        assert!(adaptive_frame_budget(200_000, 1068, 120_000, 120_000, 0).is_err());
        assert!(adaptive_frame_budget(100, 1068, 0, 24_000_000, 0).is_err());
        assert!(adaptive_frame_budget(100, 1068, 25_000_000, 24_000_000, 0).is_err());
    }
    #[test]
    fn frame_deadlines_cover_serialization_and_reject_impossible_latency() {
        assert!(frame_budget_10ms(500_000, 1068, 24_000_000, 20_000).unwrap() > 10);
        assert!(frame_budget_10ms(10_000, 1068, 120_000, 10_000).unwrap() > 10);
        assert_eq!(frame_budget_10ms(100, 1068, 24_000_000, 0).unwrap(), 10);
        assert!(frame_budget_10ms(4 * 1024 * 1024, 1068, 120_000, 0).is_err());
        for args in [(0, 1068, 120_000), (1, 0, 120_000), (1, 1068, 0)] {
            assert!(frame_budget_10ms(args.0, args.1, args.2, 0).is_err());
        }
    }
}
