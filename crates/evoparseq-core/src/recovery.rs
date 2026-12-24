//! Bounded selective acknowledgment and pacing primitives for EvoParseq.
//! Unlike BUD/Phaze compatibility, deadlines are explicit application policy.
use crate::protocol::newer;
use anyhow::{ensure, Result};
use std::collections::BTreeMap;

/// Bound ACK delay by time and half the bitmap's span, including on coarse
/// Windows timers. High-rate delivered packets must still appear in a report.
#[derive(Default)]
pub struct AckCadence {
    packets: u8,
    due: Option<u64>,
}
impl AckCadence {
    pub fn packet(&mut self, now: u64) {
        self.packets = self.packets.saturating_add(1);
        if self.packets >= 32 {
            self.force(now);
        } else if self.due.is_none() {
            self.due = Some(now.saturating_add(10_000));
        }
    }
    // Drain a few already queued datagrams before reporting a possible
    // gap. Bound by packet count as well as time on coarse timer systems.
    pub(crate) fn gap(&mut self, now: u64) {
        let until = now.saturating_add(250);
        self.due = Some(self.due.unwrap_or(until).min(until));
        self.packets = self.packets.max(28);
    }
    pub fn force(&mut self, now: u64) {
        self.due = Some(now);
    }
    pub fn due(&self) -> Option<u64> {
        self.due
    }
    pub fn sent(&mut self) {
        *self = Self::default();
    }
}

#[test]
fn gap_feedback_cannot_slide_or_override_immediate_feedback() {
    let mut c = AckCadence::default();
    c.packet(0);
    c.gap(1);
    for now in 2..5 {
        c.packet(now);
        c.gap(now);
        assert_eq!(c.due(), Some(251));
    }
    c.packet(5);
    c.gap(5);
    assert_eq!(c.due(), Some(5));
    c.sent();
    c.packet(10);
    assert_eq!(c.due(), Some(10010));
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ack {
    pub newest: Option<u32>,
    pub previous: u64,
}
impl Ack {
    /// Returns false for a duplicate or a packet outside the retained ACK window.
    pub fn observe(&mut self, sequence: u32) -> bool {
        let Some(last) = self.newest else {
            self.newest = Some(sequence);
            return true;
        };
        if newer(sequence, last) {
            let distance = sequence.wrapping_sub(last);
            self.previous = match distance {
                1..=63 => (self.previous << distance) | (1 << (distance - 1)),
                64 => 1 << 63,
                _ => 0,
            };
            self.newest = Some(sequence);
            return true;
        }
        let distance = last.wrapping_sub(sequence);
        if !(1..=64).contains(&distance) {
            return false;
        }
        let mask = 1 << (distance - 1);
        let fresh = self.previous & mask == 0;
        self.previous |= mask;
        fresh
    }
    pub fn contains(self, sequence: u32) -> bool {
        let Some(last) = self.newest else {
            return false;
        };
        if sequence == last {
            return true;
        }
        let distance = last.wrapping_sub(sequence);
        (1..=64).contains(&distance) && self.previous & (1 << (distance - 1)) != 0
    }
}

struct Pending {
    bytes: Vec<u8>,
    sent_us: u64,
    expires_us: u64,
    retries: u8,
}
pub struct Reliable {
    pending: BTreeMap<u32, Pending>,
    bytes: usize,
    max_bytes: usize,
    max_packets: usize,
}
impl Reliable {
    pub fn new(max_packets: usize, max_bytes: usize) -> Result<Self> {
        ensure!(
            max_packets > 0 && max_packets <= 64 && max_bytes > 0 && max_bytes <= 64 * 1024,
            "invalid reliable budget"
        );
        Ok(Self {
            pending: BTreeMap::new(),
            bytes: 0,
            max_bytes,
            max_packets,
        })
    }
    pub fn insert(
        &mut self,
        sequence: u32,
        bytes: &[u8],
        now_us: u64,
        deadline_us: u64,
    ) -> Result<()> {
        ensure!(
            !bytes.is_empty() && deadline_us > now_us,
            "empty or expired reliable packet"
        );
        ensure!(!self.pending.contains_key(&sequence), "sequence reuse");
        ensure!(
            self.pending.len() < self.max_packets && bytes.len() <= self.max_bytes - self.bytes,
            "reliable window full"
        );
        self.pending.insert(
            sequence,
            Pending {
                bytes: bytes.to_vec(),
                sent_us: now_us,
                expires_us: deadline_us,
                retries: 0,
            },
        );
        self.bytes += bytes.len();
        Ok(())
    }
    /// Only first-transmission ACKs generate RTT samples (Karn's algorithm).
    pub fn acknowledge(&mut self, ack: Ack, now_us: u64) -> Option<u64> {
        let mut sample = None;
        self.pending.retain(|sequence, packet| {
            if !ack.contains(*sequence) {
                return true;
            }
            self.bytes -= packet.bytes.len();
            if packet.retries == 0 && now_us >= packet.sent_us {
                sample = Some(now_us - packet.sent_us);
            }
            false
        });
        sample
    }
    /// One resend at a time; the caller must pace it alongside new media.
    /// Expiration is an explicit error, never an infinite retransmission loop.
    pub fn due(&mut self, now_us: u64, rtt_us: u64) -> Result<Option<&[u8]>> {
        ensure!(
            !self.pending.values().any(|p| now_us >= p.expires_us),
            "reliable delivery deadline expired"
        );
        let timeout = rtt_us.saturating_mul(2).clamp(10_000, 500_000);
        for packet in self.pending.values_mut() {
            if now_us.saturating_sub(packet.sent_us) >= timeout {
                packet.retries = packet.retries.saturating_add(1);
                packet.sent_us = now_us;
                return Ok(Some(&packet.bytes));
            }
        }
        Ok(None)
    }
    pub fn buffered_bytes(&self) -> usize {
        self.bytes
    }
}

/// Bounded token-bucket pacing tolerates coarse Windows timer wakeups. At most
/// 20 ms of rate budget (or one packet at low rates) may accumulate. All
/// accounted bytes, including resends, must consume this reservation.
pub struct Pacer {
    bitrate: u64,
    last_us: u64,
    credit: u128,
}
impl Pacer {
    pub fn new(bitrate: u64) -> Result<Self> {
        ensure!(
            (100_000..=240_000_000).contains(&bitrate),
            "invalid pacing bitrate"
        );
        Ok(Self {
            bitrate,
            last_us: 0,
            credit: (u128::from(bitrate) * 20_000).max(1500 * 8_000_000),
        })
    }
    pub fn set_bitrate(&mut self, bitrate: u64) -> Result<()> {
        ensure!(
            (100_000..=240_000_000).contains(&bitrate),
            "invalid pacing bitrate"
        );
        self.bitrate = bitrate;
        self.credit = self.credit.min(self.capacity());
        Ok(())
    }
    fn capacity(&self) -> u128 {
        (u128::from(self.bitrate) * 20_000).max(1500 * 8_000_000)
    }
    // On a delayed path under active protection, trim only credit earned
    // between pictures. Preserve previously funded bytes (including a coarse
    // timer wake) and leave in-flight pacing and the wire rate unchanged.
    pub fn shape_idle(&mut self, now: u64, rtt: Option<u64>, rows: u8) -> bool {
        if rows == 0
            || rtt.is_none_or(|us| us < 25_000)
            || now.saturating_sub(self.last_us) <= 8_000
        {
            return false;
        }
        let rate = u128::from(self.bitrate);
        let full = self
            .credit
            .saturating_add(u128::from(now - self.last_us) * rate)
            .min(self.capacity());
        let target = (rate * 8_000).max(1500 * 8_000_000).max(self.credit);
        self.credit = full.min(target);
        self.last_us = now;
        full > target
    }
    // Cap accumulated tokens on large recovery pictures only. Leave
    // enough credit to fit the existing TTL including one-way transit.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn shape_recovery(&mut self, now: u64, bytes: usize, ttl: u8, transit: u64) -> bool {
        let rate = u128::from(self.bitrate);
        let slack = (u64::from(ttl) * 10_000).saturating_sub(transit.saturating_add(3_000));
        let cost = bytes as u128 * 8_000_000;
        if cost < rate * 6_000 || slack == 0 {
            return false;
        }
        let available = self
            .credit
            .saturating_add(u128::from(now.saturating_sub(self.last_us)) * rate)
            .min(self.capacity());
        let target = (rate * 3_000)
            .max(1500 * 8_000_000)
            .max(cost.saturating_sub(rate * u128::from(slack)));
        if target >= available {
            return false;
        }
        self.credit = target;
        self.last_us = self.last_us.max(now);
        true
    }
    // Estimate without spending the tokens the packet loop will reserve.
    pub fn serialization_us(&self, now: u64, bytes: usize) -> u64 {
        let rate = u128::from(self.bitrate);
        let available = self
            .credit
            .saturating_add(u128::from(now.saturating_sub(self.last_us)) * rate)
            .min(self.capacity());
        (bytes as u128 * 8_000_000)
            .saturating_sub(available)
            .div_ceil(rate)
            .min(u128::from(u64::MAX)) as u64
    }
    pub fn schedule(&mut self, now_us: u64, wire_bytes: usize) -> Result<u64> {
        ensure!(
            wire_bytes > 0 && wire_bytes <= 1500,
            "invalid paced datagram"
        );
        self.credit = self
            .credit
            .saturating_add(
                u128::from(now_us.saturating_sub(self.last_us)) * u128::from(self.bitrate),
            )
            .min(self.capacity());
        self.last_us = self.last_us.max(now_us);
        let cost = wire_bytes as u128 * 8_000_000;
        if self.credit >= cost {
            self.credit -= cost;
            Ok(now_us)
        } else {
            Ok(now_us
                .saturating_add((cost - self.credit).div_ceil(u128::from(self.bitrate)) as u64))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_shaping_never_creates_tokens_or_extends_deadlines() {
        let mut p = Pacer::new(8_000_000).unwrap();
        assert!(!p.shape_recovery(0, 2000, 5, 5000));
        assert!(!p.shape_recovery(0, 19000, 1, 7000));
        assert!(p.shape_recovery(0, 19000, 2, 5000));
        assert_eq!(p.serialization_us(0, 19000), 12000);
        assert!(!p.shape_recovery(0, 20000, 2, 5000));
        assert!(p.shape_recovery(20000, 19000, 5, 5000));
        assert_eq!(p.serialization_us(20000, 19000), 16000);
        assert_eq!(p.schedule(20000, 1200).unwrap(), 20000);
    }

    #[test]
    fn wan_trim_only_limits_idle_refills_during_protection() {
        let mut p = Pacer::new(8_000_000).unwrap();
        for _ in 0..20 {
            assert_eq!(p.schedule(0, 1000).unwrap(), 0);
        }
        assert!(!p.shape_idle(20_000, None, 2));
        assert!(!p.shape_idle(20_000, Some(12_000), 1));
        assert!(!p.shape_idle(20_000, Some(60_000), 0));
        assert_eq!(p.serialization_us(20_000, 20_000), 0);
        assert!(p.shape_idle(20_000, Some(60_000), 1));
        assert_eq!(p.serialization_us(20_000, 20_000), 12_000);
        assert!(!p.shape_idle(21_000, Some(60_000), 2));
        assert_eq!(p.schedule(35_625, 1000).unwrap(), 35_625);
        assert!(p.shape_idle(50_000, Some(60_000), 2));
        assert_eq!(p.serialization_us(50_000, 20_000), 1000);
        let mut low = Pacer::new(100_000).unwrap();
        low.schedule(0, 1500).unwrap();
        assert!(!low.shape_idle(120_000, Some(80_000), 1));
        assert_eq!(low.schedule(120_000, 1500).unwrap(), 120_000);
    }

    #[test]
    fn prediction_preserves_tokens_and_caps_idle_credit() {
        let mut p = Pacer::new(8_000_000).unwrap();
        assert_eq!(p.serialization_us(0, 30_000), 10_000);
        assert_eq!(p.schedule(0, 1000).unwrap(), 0);
        assert_eq!(p.serialization_us(0, 30_000), 11_000);
        assert_eq!(p.serialization_us(500, 30_000), 10_500);
        assert_eq!(p.serialization_us(500_000, 30_000), 10_000);
    }
    #[test]
    fn ack_cadence_bounds_both_idle_delay_and_high_rate_bitmap_coverage() {
        let mut cadence = AckCadence::default();
        assert_eq!(cadence.due(), None);
        for now in 0..31 {
            cadence.packet(now);
            assert_eq!(cadence.due(), Some(10_000));
        }
        cadence.packet(31);
        assert_eq!(cadence.due(), Some(31));
        cadence.sent();
        assert_eq!(cadence.due(), None);
        cadence.packet(20_000);
        assert_eq!(cadence.due(), Some(30_000));
        cadence.force(20_001);
        assert_eq!(cadence.due(), Some(20_001));
        cadence.sent();
        cadence.packet(u64::MAX);
        assert_eq!(cadence.due(), Some(u64::MAX));
    }
    #[test]
    fn ack_handles_reordering_gaps_duplicates_and_sequence_wrap() {
        let mut ack = Ack::default();
        assert!(!ack.contains(0));
        assert!(ack.observe(u32::MAX));
        assert!(!ack.observe(u32::MAX));
        assert!(ack.observe(0));
        assert!(ack.contains(u32::MAX));
        assert!(ack.contains(0));
        assert!(ack.observe(2));
        assert!(ack.observe(1));
        assert!(!ack.observe(1));
        assert!(ack.contains(1));
        assert!(!ack.contains(3));
        assert!(ack.observe(66));
        assert!(ack.contains(2));
        assert!(!ack.contains(1));
        assert!(!ack.observe(1));
        assert!(ack.observe(200));
        assert_eq!(ack.previous, 0);
        assert!(!ack.contains(66));
        assert!(!ack.observe(200u32.wrapping_add(1 << 31)));
    }
    #[test]
    fn reliable_budget_ack_rtt_retries_and_expiration_are_independent() {
        for (packets, bytes) in [(0, 1), (65, 1), (1, 0), (1, 65537)] {
            assert!(Reliable::new(packets, bytes).is_err());
        }
        let mut r = Reliable::new(2, 4).unwrap();
        assert!(r.insert(0, &[], 0, 1).is_err());
        assert!(r.insert(0, b"a", 1, 1).is_err());
        r.insert(0, b"ab", 0, 1_000_000).unwrap();
        assert!(r.insert(0, b"x", 0, 1_000_000).is_err());
        assert!(r.insert(1, b"xyz", 0, 1_000_000).is_err());
        r.insert(1, b"cd", 1, 1_000_000).unwrap();
        assert!(r.insert(2, b"x", 0, 1_000_000).is_err());
        assert_eq!(r.buffered_bytes(), 4);
        assert!(r.due(9_999, 1).unwrap().is_none());
        assert_eq!(r.due(10_000, 1).unwrap().unwrap(), b"ab");
        let mut ack = Ack::default();
        ack.observe(0);
        assert_eq!(r.acknowledge(ack, 11_000), None);
        assert_eq!(r.buffered_bytes(), 2);
        ack.observe(1);
        assert_eq!(r.acknowledge(ack, 12_000), Some(11_999));
        assert_eq!(r.buffered_bytes(), 0);
        assert!(r.due(2_000_000, u64::MAX).unwrap().is_none());
        r.insert(2, b"a", 10, 1_000_000).unwrap();
        assert!(r.due(499_999, u64::MAX).unwrap().is_none());
        assert!(r.due(500_010, u64::MAX).unwrap().is_some());
        assert!(r.due(1_000_000, 1).is_err());
        let mut backwards = Reliable::new(1, 1).unwrap();
        backwards.insert(1, b"x", 10, 100).unwrap();
        assert_eq!(backwards.acknowledge(ack, 0), None);
    }
    #[test]
    fn packet_count_limit_and_pacing_do_not_create_catch_up_bursts() {
        let mut r = Reliable::new(1, 100).unwrap();
        r.insert(1, b"x", 0, 100).unwrap();
        assert!(r.insert(2, b"x", 0, 100).is_err());
        assert!(Pacer::new(0).is_err());
        assert!(Pacer::new(240_000_001).is_err());
        let mut p = Pacer::new(8_000_000).unwrap();
        for _ in 0..20 {
            assert_eq!(p.schedule(0, 1000).unwrap(), 0);
        }
        assert_eq!(p.schedule(0, 1000).unwrap(), 1000);
        for _ in 0..20 {
            assert_eq!(p.schedule(50_000, 1000).unwrap(), 50_000);
        }
        assert_eq!(p.schedule(50_000, 1000).unwrap(), 51_000);
        assert!(p.set_bitrate(0).is_err());
        p.set_bitrate(100_000).unwrap();
        assert!(p.schedule(0, 0).is_err());
        assert!(p.schedule(0, 1501).is_err());
        assert_eq!(p.schedule(u64::MAX, 1).unwrap(), u64::MAX);
    }
    #[test]
    fn coarse_windows_wakeups_preserve_rate_without_unbounded_bursts() {
        let mut pacer = Pacer::new(24_000_000).unwrap();
        let mut now = 0;
        let mut bytes = 0;
        while now < 1_000_000 {
            let at = pacer.schedule(now, 1100).unwrap();
            if at == now {
                bytes += 1100;
            } else {
                now = at.div_ceil(15_625) * 15_625;
            }
        }
        assert!(
            (2_850_000..=3_100_000).contains(&bytes),
            "coarse timer accounted bytes: {bytes}"
        );
        let mut burst = 0;
        while pacer.schedule(10_000_000, 1100).unwrap() == 10_000_000 {
            burst += 1100;
        }
        assert!(burst <= 60_000);
    }
    #[test]
    fn future_pacing_time_is_not_a_free_packet_reservation() {
        let mut pacer = Pacer::new(1_000_000).unwrap();
        assert_eq!(pacer.schedule(0, 1500).unwrap(), 0);
        let at = pacer.schedule(0, 1500).unwrap();
        assert!(at > 0);
        assert_eq!(pacer.schedule(at, 1500).unwrap(), at);
        assert!(pacer.schedule(at, 1500).unwrap() > at);
    }
}
