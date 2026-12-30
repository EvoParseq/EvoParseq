//! Experimental EvoParseq ACK/delay controller, not an implementation of QUIC
//! or a claim of optimal latency/fairness. All clocks are sender-local.
use crate::link::{Condition, Medium, Observation, Path, Position, Signal};
use crate::{protocol::newer, recovery::Ack};
use anyhow::{ensure, Result};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Default)]
pub struct Feedback {
    pub ack: Ack,
    pub delay_us: u32,
    pub request_idr: bool,
    pub missing: [u32; 8],
    pub missing_count: u8,
}
impl Feedback {
    pub fn nacks(&self) -> &[u32] {
        &self.missing[..usize::from(self.missing_count).min(8)]
    }
    pub(crate) fn conflicting_nacks(ack: Ack, ids: &[u32]) -> bool {
        ids.iter()
            .enumerate()
            .any(|(i, id)| ack.contains(*id) || ids[..i].contains(id))
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.delay_us <= 100_000 && self.missing_count <= 8,
            "invalid feedback limits"
        );
        ensure!(self.ack.newest.is_some(), "empty ACK report");
        ensure!(
            !Self::conflicting_nacks(self.ack, self.nacks()),
            "invalid selective NACK"
        );
        Ok(())
    }
    pub fn encode(self) -> Result<Vec<u8>> {
        self.encode_with(None)
    }
    pub(crate) fn encode_with(self, signal: Option<Signal>) -> Result<Vec<u8>> {
        self.validate()?;
        let sequence = self
            .ack
            .newest
            .ok_or_else(|| anyhow::anyhow!("empty ACK report"))?;
        let mut bytes =
            Vec::with_capacity(19 + self.nacks().len() * 4 + 2 * usize::from(signal.is_some()));
        bytes.extend([
            if signal.is_some() { 4 } else { 3 },
            u8::from(self.request_idr),
        ]);
        bytes.extend_from_slice(&sequence.to_be_bytes());
        bytes.extend_from_slice(&self.ack.previous.to_be_bytes());
        bytes.extend_from_slice(&self.delay_us.to_be_bytes());
        bytes.push(self.missing_count);
        for sequence in self.nacks() {
            bytes.extend_from_slice(&sequence.to_be_bytes());
        }
        if let Some(signal) = signal {
            ensure!(
                !signal.scan || signal.medium == Medium::Wifi,
                "scan on non-wireless adapter"
            );
            bytes.extend([
                signal.medium as u8
                    | (u8::from(signal.scan) << 2)
                    | (u8::from(signal.discards) << 3),
                signal.recovered,
            ]);
        }
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(Self::decode_with(bytes, false)?.0)
    }
    pub(crate) fn decode_with(bytes: &[u8], negotiated: bool) -> Result<(Self, Option<Signal>)> {
        let (bytes, signal) = if negotiated && bytes.first() == Some(&4) {
            let Some((payload, &[flags, recovered])) = bytes.split_last_chunk::<2>() else {
                anyhow::bail!("short link report");
            };
            ensure!(flags & 0xf0 == 0, "reserved link flags");
            let medium = match flags & 3 {
                0 => Medium::Unknown,
                1 => Medium::Wired,
                2 => Medium::Wifi,
                _ => Medium::Other,
            };
            let scan = flags & 4 != 0;
            ensure!(!scan || medium == Medium::Wifi, "invalid scan report");
            (
                payload,
                Some(Signal {
                    medium,
                    scan,
                    discards: flags & 8 != 0,
                    recovered,
                }),
            )
        } else {
            (bytes, None)
        };
        ensure!(
            bytes.len() >= 19
                && (bytes[0] == 3 || signal.is_some())
                && bytes[1] <= 1
                && bytes[18] <= 8
                && bytes.len() == 19 + usize::from(bytes[18]) * 4,
            "invalid ACK report"
        );
        let mut report = Self {
            ack: Ack {
                newest: Some(u32::from_be_bytes(bytes[2..6].try_into()?)),
                previous: u64::from_be_bytes(bytes[6..14].try_into()?),
            },
            delay_us: u32::from_be_bytes(bytes[14..18].try_into()?),
            request_idr: bytes[1] != 0,
            missing: [0; 8],
            missing_count: bytes[18],
        };
        for (dst, bytes) in report
            .missing
            .iter_mut()
            .zip(bytes[19..].as_chunks::<4>().0)
        {
            *dst = u32::from_be_bytes(*bytes);
        }
        report.validate()?;
        Ok((report, signal))
    }
}
struct Sent {
    position: Position,
    sequence: u32,
    at: u64,
    missing: bool,
    nacked: bool,
    bytes: u16,
    retried: bool,
}
// Count original traffic that could still exercise the path. Packets
// already identified as holes must not stretch a burst across an RTT.
#[derive(Default)]
struct Flight {
    first: Option<u64>,
    last: u64,
    bytes: u64,
    delivered: u64,
}

impl Flight {
    fn observe(&mut self, packet: &Sent, acknowledged: bool) {
        self.first.get_or_insert(packet.at);
        self.last = packet.at;
        self.bytes += u64::from(packet.bytes);
        if acknowledged {
            self.delivered += u64::from(packet.bytes);
        }
    }

    fn saturated(&self, rate: u32, rtt: u64) -> bool {
        let span = self.last.saturating_sub(self.first.unwrap_or(self.last));
        span >= rtt && self.bytes >= (u64::from(rate).saturating_mul(rtt) / 8_000_000).max(16_000)
    }
}

#[derive(Default)]
struct Evidence {
    clean_bytes: u64,
    holes: u64,
    nacked: u64,
    expired_nacks: u64,
    late: u64,
    late_without_retry: u64,
    unseen: u64,
    reports: u64,
}

impl Evidence {
    // At 50 Mbps the ACK bitmap can roll over before a selective repair
    // returns. Bound the exception by fresh original bytes and delay, not
    // by the interface label alone. Never ignore the loss entirely.
    fn reordered_wifi(&self, sample: Option<u64>, base: Option<u64>) -> bool {
        // Only a small, mostly late (rather than missing) cluster in an
        // exercised window. A full flight or persistent queue wins outside.
        let aged = self.holes.saturating_add(self.expired_nacks);
        (1..=12).contains(&aged)
            && self.reports >= 24
            && self.unseen == 0
            && self.late_without_retry >= aged.div_ceil(2)
            && self.clean_bytes >= aged * 64_000
            && sample.zip(base).is_some_and(|(r, b)| {
                b > 0 && (1..=12_000).contains(&r) && r <= b.saturating_add(2_000)
            })
    }

    fn radio_burst(&self, sample: Option<u64>, base: Option<u64>) -> bool {
        let aged = self.holes.saturating_add(self.expired_nacks);
        self.reports >= 24
            && self.unseen == 0
            && self.expired_nacks > 0
            && aged <= 32
            && self.clean_bytes >= (aged * 32_000).max(384_000)
            && sample.zip(base).is_some_and(|(r, b)| {
                (1..=6_000).contains(&r) && b > 0 && r <= b.saturating_add(3_000)
            })
    }

    // Includes FEC repairs and reordering. Neither is evidence that a
    // retransmission was needed. Require clean original delivery as well.
    fn scan_burst(&self, sample: Option<u64>, baseline: Option<u64>) -> bool {
        let aged = self.holes.saturating_add(self.expired_nacks);
        self.reports >= 16
            && self.unseen == 0
            && (1..=5).contains(&aged)
            && self.clean_bytes >= aged * 96_000
            && sample
                .zip(baseline)
                .is_some_and(|(r, b)| r > 0 && r <= b.saturating_add(3_000))
    }
    fn sparse_residual(&self, sample: Option<u64>) -> bool {
        let aged = self.holes.saturating_add(self.expired_nacks);
        self.short_burst(sample)
            && aged <= 3
            && self.clean_bytes >= aged * 192_000
            && self.late_without_retry >= aged * 4
    }

    fn clean_interval(&self, sample: Option<u64>) -> bool {
        matches!(sample, Some(1..=2000))
            && self.reports >= 16
            && self.clean_bytes >= 192_000
            && self.nacked == 0
            && self.expired_nacks == 0
            && self.holes == 0
            && self.unseen == 0
            && self.late == 0
    }
    // Aged holes are not proof of persistent loss. Only ease a first
    // reduction when fresh original ACKs substantially outweigh them.
    fn short_burst(&self, sample: Option<u64>) -> bool {
        let aged = self.holes.saturating_add(self.expired_nacks);
        matches!(sample, Some(1..=2000))
            && self.reports >= 16
            && self.unseen == 0
            && (1..=12).contains(&aged)
            && self.clean_bytes >= aged * 64_000
            && (aged <= 5 || self.late >= aged.div_ceil(2))
    }
}
#[derive(Default)]
struct DeliveryRecovery {
    previous: Option<u64>,
    stalls: crate::link::Interruptions,
    delayed_at: Option<u64>,
    clean_since: Option<u64>,
}

impl DeliveryRecovery {
    // Measure gaps between fresh original deliveries. Repeated high RTT
    // alone can be ordinary WAN latency. Require a short baseline and
    // a delayed packet that was actually in flight across the silence.
    fn sample(&mut self, now: u64, rtt: u64, baseline: Option<u64>) {
        let previous = self.previous.replace(now);
        let Some(base @ 1..=25_000) = baseline else {
            self.clean_since = None;
            self.delayed_at = None;
            return;
        };
        let gap = now.saturating_sub(previous.unwrap_or(now));
        if rtt > base + 5_000 || gap > 50_000 {
            self.clean_since = None;
            if gap >= 80_000 && rtt >= gap.saturating_sub(20_000) {
                self.delayed_at = Some(now);
                self.stalls.record(now, gap);
                if self.stalls.recent(now) == Some(now) {
                    log::info!(target:crate::diagnostics::TARGET,"delivery_interruption gap_us={gap} rtt_us={rtt}");
                }
            }
        } else if self.stalls.recent(now).is_some() || self.scan_gap(now).is_some() {
            self.clean_since.get_or_insert(now);
        }
    }

    fn scan_gap(&self, now: u64) -> Option<u64> {
        self.delayed_at.filter(|&t| now >= t && now - t <= 500_000)
    }

    // Only for an explicit decoder request. Confirm progress across distinct
    // low-delay original ACKs, never by the scan notification alone. Do not
    // use this shorter window for rate increases or FEC decisions.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    fn scan_resume(&self, now: u64) -> Option<u64> {
        let gap = self.scan_gap(now)?;
        let since = self.clean_since?;
        let last = self.previous?;
        (since > gap && last.saturating_sub(since) >= 4_000 && now.saturating_sub(last) <= 10_000)
            .then_some(gap)
    }

    fn restored(&self, now: u64) -> Option<u64> {
        let gap = self.stalls.recent(now)?;
        let since = self.clean_since?;
        let last = self.previous?;
        (since > gap && last.saturating_sub(since) >= 16_000 && now.saturating_sub(last) <= 25_000)
            .then_some(gap)
    }
}

pub struct Controller {
    path: Path,
    recovery: DeliveryRecovery,
    feedback_sequence: Option<u32>,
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
    last_loss_cut: Option<u64>,
    recovery_ceiling: u32,
    repair_activity: bool,
    last_repair: Option<u64>,
    last_cluster: Option<u64>,
    cluster_anchor: Option<u64>,
    recurring_cluster: Option<u64>,
    last_fresh_hole: Option<u64>,
    evidence: Evidence,
    pressure: bool,
    inflight: u64,
    delivered_bytes: u64,
    delivery_at: u64,
    delivery_bps: Option<u64>,
    parity_rows: u8,
    fec_percent: u64,
    fec_updated: u64,
    fec_data: u64,
    fec_repair: u64,
    protection_until: u64,
    pacing_delay: u64,
    pacing_sum: u64,
    pacing_sends: u64,
    pacing_at: Option<u64>,
    queue_since: Option<u64>,
    rejected_key_since: Option<u64>,
    ramp_until: u64,
    ramp_bytes: u64,
    audio_bps: u64,
    audio_sample: u64,
    audio_updated: u64,
    audio_until: u64,
}
impl Controller {
    pub fn new(cap: u32, now: u64) -> Result<Self> {
        ensure!(
            (100_000..=200_000_000).contains(&cap),
            "invalid congestion bitrate cap"
        );
        Ok(Self {
            path: Path::default(),
            recovery: DeliveryRecovery::default(),
            feedback_sequence: None,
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
            last_loss_cut: None,
            recovery_ceiling: 0,
            repair_activity: false,
            last_repair: None,
            last_cluster: None,
            cluster_anchor: None,
            recurring_cluster: None,
            last_fresh_hole: None,
            evidence: Evidence::default(),
            pressure: false,
            inflight: 0,
            delivered_bytes: 0,
            delivery_at: now,
            delivery_bps: None,
            parity_rows: 0,
            fec_percent: 0,
            fec_updated: 0,
            fec_data: 0,
            fec_repair: 0,
            protection_until: 0,
            pacing_delay: 0,
            pacing_sum: 0,
            pacing_sends: 0,
            pacing_at: None,
            queue_since: None,
            rejected_key_since: None,
            ramp_until: 0,
            ramp_bytes: 0,
            audio_bps: 0,
            audio_sample: 0,
            audio_updated: 0,
            audio_until: 0,
        })
    }
    pub fn bitrate(&self) -> u32 {
        // Header room remains in wire_budget; audio and repair share that
        // same envelope instead of being added on top of the operator cap.
        let video = u64::from(self.rate).saturating_sub(self.audio_bps * 5 / 6);
        (video * 100 / (100 + self.fec_percent))
            .max(100_000)
            .min(u64::from(self.cap)) as u32
    }
    pub fn protection_cost(&mut self, data_wire: usize, repair_wire: usize, now: u64) {
        if self.parity_rows == 0 {
            return;
        }
        // Account repair bytes over a window. A tiny delta frame may need
        // almost its own size in parity, but uses little of the wire budget.
        self.fec_data = self.fec_data.saturating_add(data_wire as u64);
        self.fec_repair = self.fec_repair.saturating_add(repair_wire as u64);
        let elapsed = now.saturating_sub(self.fec_updated);
        if elapsed >= 200_000 {
            let percent = self
                .fec_repair
                .saturating_mul(100)
                .div_ceil(self.fec_data.max(1))
                .min(200);
            let budget = u64::from(self.rate) * elapsed.min(500_000) / 8_000_000;
            self.fec_percent = if self.fec_data < budget / 2 {
                percent.min(u64::from(self.parity_rows) * 10)
            } else {
                percent
            };
            self.fec_updated = now;
            self.fec_data = 0;
            self.fec_repair = 0;
        }
    }
    // Initial burst allowance, expressed in microseconds at the wire rate.
    // Use observed delivery pressure, never an assumed radio or link speed.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn burst_credit_us(&self, now: u64) -> Option<u64> {
        let age = now.checked_sub(self.recurring_cluster?)?;
        (age < 500_000).then(|| self.path.credit(now, 2_000 + age / 125))
    }

    // Ease back from half an ACK bitmap to a full one over one second.
    pub(crate) fn burst_threshold(&self, now: u64) -> Option<usize> {
        let age = now.checked_sub(self.last_cluster?)?;
        (age < 1_000_000).then(|| 32 + (age / 31_250) as usize)
    }

    // Use the same row count for admission, cost feedback and generation.
    // Keep strong protection for reference pictures and clustered losses.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn unit_rows(&self, now: u64, parts: usize, reference: bool, period_us: u64) -> u8 {
        if parts < 2 {
            return 0;
        }

        if self.parity_rows < 2 || reference {
            return self.parity_rows;
        }
        if let Some(at) = self
            .last_cluster
            .filter(|_| self.burst_threshold(now).is_some())
        {
            // Both rows during the loss itself. On a measured short path
            // with little reported benefit, probe with P alone after two
            // clean frame intervals. A new cluster or recovery restores Q.
            let period = period_us.clamp(4_000, 25_000);
            let quiet = if parts <= 4
                && self.path.wifi(now, Medium::Unknown)
                && !self.path.recent_scan(now)
                && self.repair_rtt() <= period / 2
            {
                period
            } else {
                2 * period
            };
            if self.path.fec_sample.low_yield(now)
                && now.saturating_sub(at) >= quiet
                && self
                    .last_fresh_hole
                    .is_none_or(|t| now.saturating_sub(t) >= quiet)
                && self.repair_rtt() < period
            {
                return 1;
            }
            return self.parity_rows;
        }
        // Two rows on two to four packets cost at least half the data.
        // On a short path, also shed the extra row when a full second
        // has passed without a cluster and a retry can still fit.
        if parts <= 4
            || self.rtt_us().is_some_and(|rtt| {
                rtt.saturating_add(self.variation.saturating_mul(2))
                    < period_us.clamp(4_000, 25_000)
            })
        {
            1
        } else {
            2
        }
    }
    // Both planning and actual dequeue must include the same path margin.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn repair_rtt(&self) -> u64 {
        self.rtt_us()
            .unwrap_or(50_000)
            .saturating_add(self.jitter_us().unwrap_or(0).min(10_000) * 2)
    }
    pub fn parity_rows(&self) -> u8 {
        self.parity_rows
    }

    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn parity_sent(&mut self) {
        self.path.fec_sample.sent();
    }
    // A report repeating the same NACK cannot refresh last_cluster. A link
    // label alone never unlocks the extra part of the earned repair budget.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn clustered_repairs(&self, now: u64) -> bool {
        self.parity_rows == 2
            && self
                .last_cluster
                .is_some_and(|at| now.saturating_sub(at) < 100_000)
            && self.repair_rtt() <= 25_000
    }
    // Sampled link evidence only. A missing medium never implies Wi-Fi.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn short_wifi(&self, now: u64, local_wifi: bool) -> bool {
        (local_wifi || self.path.wifi(now, Medium::Unknown))
            && (1..=25_000).contains(&self.repair_rtt())
    }

    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn early_parity(&self, now: u64, local_wifi: bool) -> bool {
        (self.clustered_repairs(now) || self.path.recent_scan(now))
            && self.short_wifi(now, local_wifi)
    }

    // Never trade key protection latency for interleaving on a clean
    // path. The sender also checks negotiation, geometry and stripe_budget.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn protect_wifi_key(&self, now: u64, local_wifi: bool, rows: u8) -> bool {
        rows == 2 && self.short_wifi(now, local_wifi) && self.clustered_repairs(now)
    }

    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn wifi_progress(&self, now: u64) -> bool {
        self.fresh_delivery(now)
            && self.short_wifi(now, false)
            && self.queue_since.is_none()
            && self.variation <= 2_000
            && self
                .min_rtt
                .is_some_and(|base| self.rtt <= base.saturating_add(3000))
    }

    // Parity for the first lane becomes available later than for ten
    // adjacent packets. Bound that span by half a frame and six ms.
    // No timer or pacing credit is added. Neither Wi-Fi nor a single
    // missing packet is sufficient to opt a path in.
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn stripe_budget(&self, now: u64, period: u64, payload: usize, parts: u16) -> bool {
        if self.burst_threshold(now).is_none()
            || self.repair_rtt() > 25_000
            || self.queue_since.is_some()
        {
            return false;
        }
        let wire = (payload + crate::protocol::HEADER + 64 + crate::fec::OVERHEAD) as u64;
        let extra = parts
            .min(crate::fec::BAND)
            .saturating_sub(crate::fec::GROUP);
        let span = (wire * u64::from(extra) * 8_000_000).div_ceil(self.wire_budget());
        span <= (period / 2).min(6000)
    }
    pub fn queued(&mut self, delay: u64, now: u64) {
        if self
            .pacing_at
            .is_none_or(|at| now.saturating_sub(at) > 200_000)
        {
            self.pacing_sum = 0;
            self.pacing_sends = 0;
        }
        let sample = delay.min(100_000);
        self.pacing_sum = self.pacing_sum.saturating_add(sample);
        self.pacing_sends = self.pacing_sends.saturating_add(1);
        self.pacing_at = Some(now);
        self.pacing_delay = (self.pacing_delay * 7 + sample) / 8;
    }
    pub fn audio_rate(&mut self, bps: u64, now: u64) {
        let expired = now >= self.audio_until;
        let sample = bps.min(4_000_000);
        self.audio_sample = if expired {
            sample
        } else {
            (self.audio_sample * 7 + sample) / 8
        };
        self.audio_until = now.saturating_add(500_000);
        if expired || now.saturating_sub(self.audio_updated) >= 200_000 {
            self.audio_bps = self.audio_sample.div_ceil(64_000) * 64_000;
            self.audio_updated = now;
        }
    }
    pub fn retransmitted(&mut self, sequence: u32) {
        if let Some(packet) = self.pending.iter_mut().find(|p| p.sequence == sequence) {
            packet.retried = true;
        }
    }
    pub fn abandoned(&mut self, sequence: u32) -> Result<()> {
        ensure!(
            self.last_sent.is_none_or(|last| newer(sequence, last)),
            "packet sequence reuse"
        );
        self.last_sent = Some(sequence);
        Ok(())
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
    pub fn start_fixed_qp(&mut self, now: u64) {
        self.ramp_until = now.saturating_add(8_000_000);
    }
    fn growth(&self, now: u64, sample: Option<u64>) -> u32 {
        // Require a substantial acknowledged portion of this 200ms window.
        let exercised = self.ramp_bytes >= u64::from(self.rate) / 80;
        let clean = sample
            .zip(self.min_rtt)
            .is_some_and(|(r, b)| r <= b.saturating_add(3000));
        // Only accelerate back towards a previously exercised rate after
        // two control intervals without fresh repair activity.
        if self.recovery_ceiling > self.rate
            && !self.repair_activity
            && self
                .last_repair
                .is_none_or(|last| now.saturating_sub(last) >= 400_000)
            && exercised
            && (clean
                || sample
                    .zip(self.min_rtt)
                    .is_some_and(|(r, b)| self.path.wan_clean(now, b, r, self.rtt)))
            && self
                .last_loss_cut
                .is_some_and(|last| (400_000..=4_000_000).contains(&now.saturating_sub(last)))
        {
            let wifi_clear = !self.pressure
                && self.path.wifi(now, Medium::Unknown)
                && self
                    .last_cluster
                    .is_some_and(|t| (400_000..=1_500_000).contains(&now.saturating_sub(t)))
                && self.evidence.expired_nacks == 0
                && self.evidence.holes == 0
                && self.evidence.nacked == 0
                && self.evidence.unseen == 0
                && self.evidence.reports >= 16
                && self.evidence.clean_bytes >= u64::from(self.rate) / 80;
            let resumed = clean
                && (self.recovery.restored(now).is_some() || wifi_clear)
                && self.queue_since.is_none()
                && self.variation <= 2_000
                && self
                    .min_rtt
                    .is_some_and(|base| self.rtt <= base.saturating_add(3000));
            let step = if resumed {
                self.rate / 3
            } else {
                self.rate / 5
            };
            return step.min(self.recovery_ceiling - self.rate);
        }
        if now < self.ramp_until && exercised && clean {
            self.rate / 3
        } else {
            (self.rate / 10).max(100_000)
        }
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
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn scan_interruption(&self, now: u64) -> Option<u64> {
        let gap = self.recovery.scan_gap(now)?;
        (self.path.recent_scan(now) && self.path.recent_scan(gap)).then_some(gap)
    }

    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn fresh_delivery(&self, now: u64) -> bool {
        self.recovery.previous == Some(now)
    }

    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub(crate) fn restored_delivery(&self, now: u64) -> Option<u64> {
        self.path
            .recent_scan(now)
            .then(|| self.recovery.scan_resume(now))
            .flatten()
            .filter(|&gap| self.path.recent_scan(gap))
            .or_else(|| self.recovery.restored(now))
    }
    pub fn sent(&mut self, sequence: u32, bytes: usize, now: u64) -> Result<()> {
        self.sent_at_position(sequence, bytes, now, Position::Unknown)
    }
    pub(crate) fn sent_at_position(
        &mut self,
        sequence: u32,
        bytes: usize,
        now: u64,
        position: Position,
    ) -> Result<()> {
        ensure!(bytes > 0 && bytes <= 1500, "invalid accounted packet size");
        ensure!(
            self.last_sent.is_none_or(|last| newer(sequence, last)),
            "packet sequence reuse"
        );
        // Grow only as needed, up to 768 KiB of records on 64-bit targets.
        // History eviction is missing telemetry, never congestion evidence.
        if self.pending.len() == 32768 {
            if let Some(old) = self.pending.pop_front() {
                self.inflight = self.inflight.saturating_sub(u64::from(old.bytes));
            }
        }
        self.pending.push_back(Sent {
            position,
            sequence,
            at: now,
            missing: false,
            nacked: false,
            bytes: bytes as u16,
            retried: false,
        });
        self.inflight = self.inflight.saturating_add(bytes as u64);
        self.last_sent = Some(sequence);
        self.feedback_deadline
            .get_or_insert(now.saturating_add(500_000));
        Ok(())
    }
    pub fn feedback(&mut self, report: Feedback, now: u64) -> Result<()> {
        self.feedback_on(report, now, None, Observation::default())
    }
    pub(crate) fn feedback_on(
        &mut self,
        report: Feedback,
        now: u64,
        feedback_sequence: Option<u32>,
        mut observation: Observation,
    ) -> Result<()> {
        report.validate()?;
        let sequence = report
            .ack
            .newest
            .ok_or_else(|| anyhow::anyhow!("empty ACK"))?;
        ensure!(
            self.last_sent.is_some_and(|last| !newer(sequence, last)),
            "ACK refers to unsent packet"
        );
        ensure!(
            report
                .nacks()
                .iter()
                .all(|seq| self.last_sent.is_some_and(|last| !newer(*seq, last))),
            "NACK refers to unsent packet"
        );
        let mut ordered = true;
        if let Some(seq) = feedback_sequence {
            if self.feedback_sequence.is_none_or(|last| newer(seq, last)) {
                self.feedback_sequence = Some(seq);
            } else {
                // Older ACKs can still retire packets, never renew link evidence.
                observation.remote = None;
                ordered = false;
            }
        }
        self.path.observe(observation, now, self.min_rtt);
        let mut flight = Flight::default();
        let horizon = self.rtt.saturating_mul(3).max(100_000);
        let mut sample = None;
        let mut delivered = false;
        let previously_nacked = self.evidence.nacked;
        let mut pressure = false;
        self.pending.retain_mut(|packet| {
            let acknowledged = report.ack.contains(packet.sequence);
            let behind = newer(sequence, packet.sequence);
            let age = now.saturating_sub(packet.at);
            if !acknowledged && !packet.nacked && report.nacks().contains(&packet.sequence) {
                packet.nacked = true;
                self.path.record(packet.position);
                self.evidence.nacked += 1;
            }
            if (acknowledged || !behind)
                && !packet.missing
                && !packet.retried
                && !packet.nacked
                && age <= horizon
            {
                flight.observe(packet, acknowledged);
            }
            if acknowledged {
                delivered = true;
                if packet.missing || packet.nacked {
                    self.evidence.late += 1;
                    self.evidence.late_without_retry += u64::from(!packet.retried);
                }
                self.inflight = self.inflight.saturating_sub(u64::from(packet.bytes));
                if packet.sequence == sequence && !packet.retried && now >= packet.at {
                    let raw = now - packet.at;
                    // A receiver wait exceeding the observed round trip is
                    // inconsistent telemetry, not evidence of a near-zero path.
                    if let Some(adjusted) = raw
                        .checked_sub(u64::from(report.delay_us))
                        .filter(|n| *n > 0)
                    {
                        sample = Some(adjusted.max(100));
                    }
                }
                return false;
            }
            // This is unacknowledged pressure, not definitive packet-loss
            // telemetry: ACK reports themselves may be lost or reordered.
            if behind
                && sequence.wrapping_sub(packet.sequence) > 64
                && age > self.rtt.saturating_mul(3).max(50_000)
            {
                pressure |= packet.missing || packet.nacked;
                if packet.nacked {
                    self.evidence.expired_nacks += 1;
                } else if packet.missing {
                    self.evidence.holes += 1;
                } else {
                    self.evidence.unseen += 1;
                }
                self.inflight = self.inflight.saturating_sub(u64::from(packet.bytes));
                return false;
            }
            if behind && sequence.wrapping_sub(packet.sequence) <= 64 {
                packet.missing = true;
            }
            true
        });
        // Require distinct, outstanding packets. Repeated feedback for a
        // single hole must not hold the burst limiter open.
        let fresh_holes = self.evidence.nacked - previously_nacked;
        // Short radio outages can straddle feedback packets. Count separate
        // new losses within one frame, never repeated reports of one loss.
        let clustered = fresh_holes >= 2
            || (fresh_holes == 1
                && self
                    .last_fresh_hole
                    .is_some_and(|t| now.saturating_sub(t) <= 16_000));
        if fresh_holes != 0 {
            self.last_fresh_hole = Some(now);
        }
        if clustered {
            // Several reports about one short outage are one episode.
            match self.cluster_anchor.map(|t| now.saturating_sub(t)) {
                Some(0..=16_000) => {}
                gap => {
                    self.cluster_anchor = Some(now);
                    self.recurring_cluster = gap.filter(|&us| us <= 1_000_000).map(|_| now);
                }
            }
            self.last_cluster = Some(now);
        }
        self.evidence.reports += u64::from(delivered);
        let saturated = flight.saturated(self.rate, self.rtt);
        let first_sent_at = flight.first.unwrap_or(now);
        let delivered_bytes = flight.delivered;
        self.evidence.clean_bytes = self.evidence.clean_bytes.saturating_add(delivered_bytes);
        if !report.nacks().is_empty()
            || report.request_idr
            || pressure
            || observation.remote.is_some_and(|s| s.recovered > 0)
        {
            self.last_repair = Some(now);
            self.repair_activity = true;
        } else if self.recurring_cluster.is_some()
            && report.ack.previous == u64::MAX
            && sample.is_some()
            && delivered_bytes > 0
            && self.last_repair.is_some_and(|last| {
                first_sent_at.saturating_sub(last) >= self.rtt.saturating_mul(2).max(100_000)
            })
        {
            // A full ACK history plus fresh delivery after a quiet interval
            // retires only the extra split. Preserve FEC and normal pacing.
            self.recurring_cluster = None;
        }
        let old_rows = self.parity_rows;
        // Repeated NACKs still request selective repair, but cannot keep
        // extending a two-row FEC window without new loss evidence.
        if fresh_holes > 0 || pressure || report.request_idr {
            self.parity_rows = if clustered
                || report.nacks().len() >= 2
                || (report.request_idr && self.burst_threshold(now).is_some())
            {
                2
            } else {
                self.parity_rows.max(1)
            };
            self.protection_until = now.saturating_add(2_000_000);
        } else if self.parity_rows == 1 && now < self.path.fec_until {
            // Confirmed FEC recovery keeps only the last existing row alive.
            self.protection_until = self.protection_until.max(self.path.fec_until);
        } else if self.parity_rows > 0 && now >= self.protection_until {
            self.parity_rows -= 1;
            self.protection_until = now.saturating_add(2_000_000);
        }
        if old_rows != self.parity_rows {
            self.fec_percent = u64::from(self.parity_rows) * 10;
            self.fec_updated = now;
            self.fec_data = 0;
            self.fec_repair = 0;
        }
        self.pressure |= pressure;
        if !delivered {
            return Ok(());
        }
        // An application-limited batch measures content volume, not link capacity.
        // Discard its history before a later busy frame can use that estimate.
        if !saturated {
            self.delivery_at = now;
            self.delivered_bytes = 0;
            self.delivery_bps = None;
        } else {
            if self.delivered_bytes == 0 {
                // Exclude the idle gap preceding the first packet of this batch.
                self.delivery_at = self.delivery_at.max(first_sent_at);
            }
            self.delivered_bytes = self.delivered_bytes.saturating_add(delivered_bytes);
            let elapsed = now.saturating_sub(self.delivery_at);
            if (20_000..=500_000).contains(&elapsed) && self.delivered_bytes >= 16_000 {
                let measured = self.delivered_bytes.saturating_mul(8_000_000) / elapsed;
                self.delivery_bps = Some(
                    self.delivery_bps
                        .map_or(measured, |old| (old * 3 + measured) / 4),
                );
                self.delivery_at = now;
                self.delivered_bytes = 0;
            } else if elapsed > 500_000 {
                self.delivery_at = now;
                self.delivered_bytes = 0;
                self.delivery_bps = None;
            }
        }
        // Old holes in the ACK bitmap do not imply an ongoing outage.
        self.feedback_deadline = self
            .pending
            .back()
            .filter(|packet| newer(packet.sequence, sequence))
            .map(|_| now.saturating_add(500_000));
        if now < self.ramp_until || self.recovery_ceiling > self.rate {
            self.ramp_bytes = self.ramp_bytes.saturating_add(delivered_bytes);
        }
        if let Some(sample) = sample {
            // Delayed originals may already be outside the throughput
            // estimator's 100 ms horizon. Still count their measured RTT.
            if ordered {
                self.recovery.sample(now, sample, self.min_rtt);
            }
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
        // A queue must persist between evaluations. A clean intervening ACK
        // invalidates confirmation even when the next frame arrives in a burst.
        if sample
            .zip(self.min_rtt)
            .is_some_and(|(recent, base)| recent <= base.saturating_add((base / 4).max(5_000)))
        {
            self.queue_since = None;
        }
        if now.saturating_sub(self.last_update) >= 200_000 {
            let smoothed_queue = self.min_rtt.is_some_and(|base| {
                self.rtt
                    > base
                        .saturating_add((base / 4).max(5_000).max((self.variation / 4).min(10_000)))
            });
            // The EWMA must not keep asserting congestion after fresh clean
            // RTT samples have already cleared a transient queue.
            let queued = smoothed_queue
                && sample.zip(self.min_rtt).is_some_and(|(recent, base)| {
                    recent
                        > base.saturating_add(
                            (base / 4).max(5_000).max((self.variation / 4).min(10_000)),
                        )
                });
            let previous_rate = self.rate;
            // A single RTT excursion is not a standing queue. Hold the probe
            // rate during confirmation; socket backpressure and loss react immediately.
            let standing_queue = if queued {
                let since = *self.queue_since.get_or_insert(now);
                now.saturating_sub(since) >= 200_000
                    && (saturated
                        || sample
                            .is_some_and(|v| v > self.min_rtt.unwrap_or(v).saturating_add(50_000)))
            } else {
                self.queue_since = None;
                false
            };
            // The EWMA of one slow datagram must not keep reducing the rate
            // after clean sends or when no fresh send-delay evidence exists.
            let send_mean = self.pacing_sum.checked_div(self.pacing_sends).unwrap_or(0);
            let send_pressure = send_mean > 5_000
                && self
                    .pacing_at
                    .is_some_and(|at| now.saturating_sub(at) <= 200_000);
            let constrained = standing_queue || send_pressure;
            let condition = self.path.evaluate(
                now,
                observation.local.medium,
                self.pressure,
                constrained || queued,
                self.last_cluster
                    .is_some_and(|t| t >= self.last_update && now.saturating_sub(t) <= 200_000),
            );
            if self.pressure || constrained {
                self.ramp_until = 0;
            }
            // ACK bitmap holes can age out across adjacent windows. Charge a burst once;
            // persistent queue or fresh socket pressure still takes precedence.
            let repeat_loss = self.pressure
                && !constrained
                && self
                    .last_loss_cut
                    .is_some_and(|last| now.saturating_sub(last) < 700_000);
            if constrained {
                self.recovery_ceiling = 0;
            }
            let short_burst = self.pressure
                && !constrained
                && !smoothed_queue
                && now.saturating_sub(self.last_update) <= 300_000
                && self
                    .last_loss_cut
                    .is_none_or(|last| now.saturating_sub(last) > 4_000_000)
                && (self.evidence.short_burst(sample)
                    || (condition == Condition::Burst
                        && self.path.wifi(now, observation.local.medium)
                        && self
                            .last_cluster
                            .is_some_and(|t| now.saturating_sub(t) <= 300_000)
                        && (self.evidence.radio_burst(sample, self.min_rtt)
                            || (!saturated
                                && self.variation <= 2000
                                && self.evidence.reordered_wifi(sample, self.min_rtt))))
                    || (condition == Condition::ScanOverlap
                        && !saturated
                        && self.evidence.scan_burst(sample, self.min_rtt)));
            self.rate = if repeat_loss {
                self.rate
            } else if self.pressure {
                // A full flight alone does not establish a standing queue.
                // Keep reacting to sustained loss without compounding 30%
                // cuts on every feedback burst at low delay.
                let repeated = !constrained
                    && self
                        .last_loss_cut
                        .is_some_and(|last| now.saturating_sub(last) <= 1_500_000);
                if !constrained && !repeated {
                    self.recovery_ceiling = self.rate;
                }
                self.last_loss_cut = Some(now);
                let bitmap_only =
                    !constrained && self.evidence.holes > 0 && self.evidence.expired_nacks == 0;
                // A single aged selective hole in an application-limited,
                // low-delay flight warrants a small cut. Preserve the stronger
                // response to clusters, queueing and exhausted links.
                let isolated = !constrained
                    && !saturated
                    && !smoothed_queue
                    && self.evidence.expired_nacks == 1
                    && self.evidence.holes == 0
                    && self.burst_threshold(now).is_none()
                    && sample.is_some();
                let percent = if !constrained
                    && !smoothed_queue
                    && !saturated
                    && !repeated
                    && now.saturating_sub(self.last_update) <= 300_000
                    && self.evidence.sparse_residual(sample)
                {
                    95
                } else if isolated || (short_burst && bitmap_only) {
                    90
                } else if short_burst {
                    85
                } else {
                    match (bitmap_only, repeated) {
                        (true, true) => 90,
                        (true, false) | (false, true) => 85,
                        (false, false) => 70,
                    }
                };
                (u64::from(self.rate) * percent / 100) as u32
            } else if constrained {
                (u64::from(self.rate) * 85 / 100) as u32
            } else if queued || (smoothed_queue && sample.is_none()) {
                self.rate
            } else {
                self.rate.saturating_add(self.growth(now, sample))
            };
            if constrained && saturated {
                if let Some(delivered) = self.delivery_bps {
                    self.rate = self.rate.min(
                        (delivered * 5 / 6)
                            .max(u64::from(self.min))
                            // Delayed ACKs alone can undercount a whole burst.
                            // Require more evidence before cutting again.
                            .max(if !send_pressure && !self.pressure {
                                u64::from(previous_rate) * 7 / 10
                            } else {
                                0
                            })
                            .min(u64::from(u32::MAX)) as u32,
                    );
                }
            }
            // Avoid blind additive growth when substantially more than two
            // measured RTTs of data is still outstanding. Even ambiguous ACK
            // gaps can hold growth, but never establish a capacity ceiling.
            let bdp = u64::from(self.rate).saturating_mul(self.rtt) / 8_000_000;
            if !self.pressure && !constrained && self.inflight > bdp.saturating_mul(2).max(16_000) {
                self.rate = self.rate.min(previous_rate);
            }
            self.rate = self.rate.clamp(self.min, self.cap);
            if self.rate < previous_rate {
                log::info!(target:crate::diagnostics::TARGET,"congestion_rate_reduced previous_bps={} target_bps={} loss_pressure={} standing_queue={} send_delay_us={} window_send_delay_us={} fresh_send_pressure={} baseline_rtt_us={:?} sample_rtt_us={:?} measured_capacity_used={} short_burst={short_burst}",previous_rate,self.rate,self.pressure,standing_queue,self.pacing_delay,send_mean,send_pressure,self.min_rtt,sample,constrained&&saturated&&self.delivery_bps.is_some());
            }
            // Shorten only an existing protection lease. A new loss
            // renews it normally and the regular expiry drops one row.
            if self.parity_rows > 0
                && !self.repair_activity
                && !constrained
                && !smoothed_queue
                && !self.pressure
                && now >= self.path.fec_until
                && self.evidence.clean_interval(sample)
            {
                self.protection_until = self.protection_until.min(now.saturating_add(300_000));
            }
            let ev = &self.evidence;
            if ev.holes > 0
                || ev.late > 0
                || ev.unseen > 0
                || self.repair_activity
                || self.rate < previous_rate
            {
                log::info!(target:crate::diagnostics::TARGET,"video_loss_window elapsed_us={} ack_reports={} aged_ack_holes={} explicit_nacks={} aged_nacks={} late_acks={} outside_bitmap={} inflight_bytes={} fresh_flight_bytes={} saturated={} loss_cut_held={} rate_bps={} clean_bytes={} late_without_retry={}",now.saturating_sub(self.last_update),ev.reports,ev.holes,ev.nacked,ev.expired_nacks,ev.late,ev.unseen,self.inflight,flight.bytes,saturated,repeat_loss,self.rate,ev.clean_bytes,ev.late_without_retry);
            }
            self.evidence = Evidence::default();
            self.repair_activity = false;
            self.last_update = now;
            self.ramp_bytes = 0;
            self.pressure = false;
            self.pacing_sum = 0;
            self.pacing_sends = 0;
        }
        Ok(())
    }
    // Fixed-QP encoders cannot shrink an IDR to follow a sudden rate cut.
    // Without an admitted picture there are no new ACKs to resume growth.
    // Probe only after repeated local rejection, with the normal pacer, FEC
    // and deadline still in force. Never exceed the configured rate.
    pub fn key_admitted(&mut self) {
        self.rejected_key_since = None;
    }
    pub fn key_rejected(&mut self, now: u64, pace: impl FnOnce(u64) -> Result<()>) -> bool {
        let since = self.rejected_key_since.get_or_insert(now);
        if now.saturating_sub(*since) < 250_000 || self.rate == self.cap {
            return false;
        }
        if self.feedback_deadline.is_some() {
            return false;
        }
        let next = self.rate.saturating_mul(2).min(self.cap);
        if pace(u64::from(next) * 12 / 10).is_err() {
            log::warn!(target:crate::diagnostics::TARGET,"idr_budget_probe_pacer_failed");
            return false;
        }
        *since = now;
        self.rate = next;
        self.delivery_bps = None;
        self.delivered_bytes = 0;
        self.queue_since = None;
        log::info!(target:crate::diagnostics::TARGET,"idr_budget_probe rate_bps={}",self.rate);
        true
    }
    pub fn tick(&mut self, now: u64) {
        if now >= self.audio_until {
            self.audio_bps = 0;
        }
        if self
            .feedback_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            // Only a new transmission can arm another timeout. Otherwise
            // an idle desktop would keep waking and halving the bitrate.
            self.feedback_deadline = None;
            self.recovery = DeliveryRecovery::default();
            self.evidence = Evidence::default();
            self.pressure = false;
            self.repair_activity = false;
            self.recovery_ceiling = 0;
            self.ramp_bytes = 0;
            self.ramp_until = 0;
            self.rate = (self.rate / 2).max(self.min);
            self.last_loss_cut = Some(now);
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
            && bytes <= 4 * crate::protocol::MAX_FRAME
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
    pub(super) fn report(sequence: u32) -> Feedback {
        Feedback {
            ack: Ack {
                newest: Some(sequence),
                previous: u64::MAX,
            },
            delay_us: 0,
            request_idr: false,
            ..Default::default()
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
        assert_eq!(c.bitrate(), grown);
        assert_eq!(c.jitter_us(), Some(47_500));
        c.sent(3, 1000, 550_000).unwrap();
        c.feedback(report(3), 750_000).unwrap();
        assert!(c.bitrate() < grown);
        c.sent(4, 1000, 800_000).unwrap();
        let before = c.bitrate();
        c.tick(1_300_000);
        assert!(c.bitrate() < before);
        for time in 2..20 {
            let at = time * 1_000_000;
            c.sent(time as u32 + 3, 1000, at - 500_000).unwrap();
            c.tick(at);
        }
        assert_eq!(c.bitrate(), 1_000_000);
        c.feedback(report(22), 20_000_000).unwrap();
        assert!(c.bitrate() > 1_000_000);
        let before = c.bitrate();
        c.feedback(report(22), 21_000_000).unwrap();
        assert_eq!(c.bitrate(), before); // duplicate feedback cannot ramp rate
        for seq in 23..549 {
            c.sent(seq, 1000, 22_000_000).unwrap();
        }
        assert_eq!(c.pending.len(), 526);
        c.feedback(report(548), 23_000_000).unwrap();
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
    fn old_holes_and_retried_packets_do_not_turn_a_short_burst_into_capacity() {
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.min_rtt = Some(5_000);
        c.rtt = 5_000;
        c.sent(0, 1000, 0).unwrap();
        c.sent(1, 1000, 1000).unwrap();
        c.sent(2, 1000, 2000).unwrap();
        c.feedback(
            Feedback {
                ack: Ack {
                    newest: Some(2),
                    previous: 0,
                },
                ..report(2)
            },
            7000,
        )
        .unwrap();
        c.sent(3, 1000, 8000).unwrap();
        c.retransmitted(3);
        for id in 4..36 {
            c.sent(id, 1000, 30_000).unwrap();
        }
        c.feedback(report(35), 35_000).unwrap();
        assert_eq!(c.evidence.late, 2);
        assert_eq!(c.evidence.late_without_retry, 2);
        assert_eq!(c.delivery_bps, None);
        assert_eq!(c.inflight, 0);
        assert!(!c.pressure);
    }

    #[test]
    fn variable_paths_keep_fec_and_discount_late_repairs() {
        let mut c = Controller::new(100_000_000, 0).unwrap();
        assert_eq!(c.repair_rtt(), 50000);
        c.min_rtt = Some(5000);
        c.rtt = 15000;
        c.variation = 6000;
        c.parity_rows = 2;
        assert_eq!(c.repair_rtt(), 27000);
        assert_eq!(c.unit_rows(0, 40, false, 25_000), 2);
        c.variation = 20000;
        assert_eq!(c.repair_rtt(), 35000);
        c.variation = 100;
        assert_eq!(c.unit_rows(0, 40, false, 25_000), 1);
        assert_eq!(c.unit_rows(0, 40, false, 8_333), 2);
        assert_eq!(c.unit_rows(0, 40, false, 16_667), 1);
        c.last_cluster = Some(100);
        c.parity_rows = 1;
        c.sent(1, 1000, 100).unwrap();
        let mut f = report(1);
        f.request_idr = true;
        c.feedback(f, 5000).unwrap();
        assert_eq!(c.parity_rows(), 2);
    }
    #[test]
    fn clean_delivery_shortens_fec_lease_and_sparse_residual_still_reduces_rate() {
        for pressure in [false, true] {
            let mut c = Controller::new(50_000_000, 0).unwrap();
            c.rate = c.cap;
            c.parity_rows = 2;
            c.protection_until = 2_000_000;
            c.pressure = pressure;
            c.evidence = Evidence {
                reports: 40,
                clean_bytes: 600_000,
                ..Default::default()
            };
            assert!(!c.evidence.clean_interval(None));
            if pressure {
                c.evidence.expired_nacks = 2;
                c.evidence.late = 12;
                assert!(!c.evidence.sparse_residual(Some(900)));
                c.evidence.late_without_retry = 10;
                assert!(c.evidence.sparse_residual(Some(900)));
            }
            c.sent(1, 1000, 199_350).unwrap();
            c.feedback(report(1), 200_000).unwrap();
            if pressure {
                assert_eq!(c.rate, 47_500_000);
                assert_eq!(c.protection_until, 2_000_000);
            } else {
                assert_eq!(c.protection_until, 500_000);
                c.sent(2, 1000, 499_350).unwrap();
                c.feedback(report(2), 500_000).unwrap();
                assert_eq!(c.parity_rows, 1);
            }
        }
    }
    #[test]
    fn short_burst_needs_fresh_original_delivery_and_bounded_loss() {
        let mut ev = Evidence {
            reports: 40,
            holes: 3,
            expired_nacks: 8,
            late: 7,
            clean_bytes: 800_000,
            ..Default::default()
        };
        assert!(ev.short_burst(Some(650)));
        for sample in [None, Some(0), Some(2001)] {
            assert!(!ev.short_burst(sample));
        }
        ev.late = 5;
        assert!(!ev.short_burst(Some(650)));
        ev.expired_nacks = 2;
        assert!(ev.short_burst(Some(650)));
        ev.unseen = 1;
        assert!(!ev.short_burst(Some(650)));
        ev.unseen = 0;
        ev.clean_bytes = 319_999;
        assert!(!ev.short_burst(Some(650)));
        ev.clean_bytes = 1_000_000;
        ev.expired_nacks = 10;
        ev.late = 20;
        assert!(!ev.short_burst(Some(650)));
    }
    #[test]
    fn fast_isolated_burst_still_cuts_and_backpressure_keeps_full_response() {
        for (explicit, delay, previous, expected) in [
            (0, 0, None, 45_000_000),
            (1, 0, None, 42_500_000),
            (1, 6000, None, 35_000_000),
            (1, 0, Some(0), 50_000_000),
        ] {
            let mut c = Controller::new(50_000_000, 0).unwrap();
            c.rate = c.cap;
            c.last_loss_cut = previous;
            c.pressure = true;
            c.evidence = Evidence {
                reports: 40,
                holes: 2,
                expired_nacks: explicit,
                clean_bytes: 500_000,
                ..Default::default()
            };
            c.sent(1, 1000, 199_350).unwrap();
            if delay > 0 {
                c.queued(delay, 199_800);
            }
            c.feedback(report(1), 200_000).unwrap();
            assert_eq!(c.rate, expected);
        }
    }
    #[test]
    fn isolated_expired_nack_reduces_rate_without_full_burst_cut() {
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.rate = c.cap;
        c.sent(1, 1000, 195000).unwrap();
        c.evidence.expired_nacks = 1;
        c.pressure = true;
        c.feedback(report(1), 200000).unwrap();
        assert_eq!(c.rate, 36_000_000);
    }
    #[test]
    fn wifi_parity_requires_fresh_evidence_and_short_flight() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        c.path.observe(
            Observation {
                remote: Some(Signal {
                    medium: Medium::Wifi,
                    scan: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
            10,
            None,
        );
        assert!(!c.early_parity(10, false));
        c.min_rtt = Some(6000);
        c.rtt = 6000;
        c.variation = 1500;
        assert!(c.early_parity(11, false));
        assert!(!c.early_parity(500_010, false));
        assert!(c.short_wifi(500_010, false));
        assert!(!c.short_wifi(2_500_010, false));
        c.last_cluster = Some(3_000_000);
        c.parity_rows = 2;
        assert!(!c.early_parity(3_000_001, false));
        assert!(c.early_parity(3_000_001, true));
        c.rtt = 25_001;
        assert!(!c.early_parity(3_000_002, true));
    }

    #[test]
    fn repair_extension_requires_recent_cluster_and_short_measured_flight() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        c.last_cluster = Some(1);
        c.parity_rows = 2;
        assert!(!c.clustered_repairs(1));
        c.min_rtt = Some(4000);
        c.rtt = 5000;
        c.variation = 1000;
        assert!(c.clustered_repairs(100_000));
        assert!(!c.clustered_repairs(100_001));
        c.rtt = 24_000;
        assert!(!c.clustered_repairs(2));
        c.rtt = 4000;
        c.parity_rows = 1;
        assert!(!c.clustered_repairs(3));
    }

    #[test]
    fn recovery_needs_independent_stalls_then_sustained_fresh_progress() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        for (now, rtt) in [
            (1, 4000),
            (120_001, 119_000),
            (130_001, 120_000),
            (145_001, 3900),
            (165_001, 4100),
        ] {
            c.recovery.sample(now, rtt, Some(3000));
        }
        assert_eq!(c.restored_delivery(165_001), None);
        c.recovery.sample(290_001, 125_000, Some(3000));
        c.recovery.sample(300_001, 4200, Some(3000));
        assert_eq!(c.restored_delivery(310_001), None);
        c.recovery.sample(325_001, 4100, Some(3000));
        assert_eq!(c.restored_delivery(325_001), Some(290_001));
        assert_eq!(c.restored_delivery(351_001), None);
        c.recovery.sample(352_001, 12_000, Some(3000));
        assert_eq!(c.restored_delivery(352_001), None);
        c.recovery.sample(470_001, 120_000, Some(95_000));
        c.recovery.sample(585_001, 115_000, None);
        assert_eq!(c.restored_delivery(585_001), None);
    }

    #[test]
    fn protection_tracks_unit_cost_clusters_and_retry_latency() {
        let mut c = Controller::new(100_000_000, 0).unwrap();
        assert_eq!(c.unit_rows(0, 40, false, 25_000), 0);
        c.parity_rows = 2;
        assert_eq!(c.unit_rows(0, 1, true, 25_000), 0);
        assert_eq!(c.unit_rows(0, 40, false, 25_000), 2);
        assert_eq!(c.unit_rows(0, 4, false, 25_000), 1);
        assert_eq!(c.unit_rows(0, 4, true, 25_000), 2);
        c.min_rtt = Some(5000);
        c.rtt = 5000;
        c.last_cluster = Some(10);
        assert_eq!(c.unit_rows(10, 4, false, 25_000), 2);
        assert_eq!(c.unit_rows(1_000_010, 40, false, 25_000), 1);
        c.rtt = 60000;
        assert_eq!(c.unit_rows(1_000_010, 40, false, 25_000), 2);
    }
    #[test]
    fn independent_losses_across_feedback_packets_raise_protection_once() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        for seq in 1..=5 {
            c.sent(seq, 1000, 0).unwrap();
        }
        let mut f = report(5);
        f.ack.previous = 0;
        f.missing_count = 1;
        f.missing[0] = 1;
        c.feedback(f, 1_000).unwrap();
        c.feedback(f, 2_000).unwrap();
        assert_eq!(c.burst_threshold(2_000), None);
        f.missing[0] = 2;
        c.feedback(f, 3_000).unwrap();
        assert_eq!(c.parity_rows(), 2);
        assert_eq!(c.burst_threshold(3_000), Some(32));
        c.feedback(f, 4_000).unwrap();
        assert_eq!(c.last_cluster, Some(3000));
    }
    #[test]
    fn burst_credit_needs_distinct_loss_episodes_and_relaxes_without_new_feedback() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        assert_eq!(c.burst_credit_us(0), None);
        let cluster = |c: &mut Controller, now, first| {
            for seq in first..=first + 2 {
                c.sent(seq, 1000, now - 1000).unwrap();
            }
            let mut f = report(first + 2);
            f.ack.previous = 0;
            f.missing[..2].copy_from_slice(&[first, first + 1]);
            f.missing_count = 2;
            c.feedback(f, now).unwrap();
            c.feedback(f, now + 1).unwrap();
        };
        cluster(&mut c, 2_000, 1);
        cluster(&mut c, 5_000, 4);
        assert_eq!(c.burst_credit_us(5_001), None);
        cluster(&mut c, 30_000, 7);
        assert_eq!(c.burst_credit_us(30_000), Some(2_000));
        assert_eq!(c.burst_credit_us(280_000), Some(4_000));
        assert_eq!(c.burst_credit_us(530_000), None);
        cluster(&mut c, 1_100_000, 10);
        assert_eq!(c.burst_credit_us(1_100_000), None);
    }
    #[test]
    fn clean_delivery_retires_only_the_extra_split() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        c.last_cluster = Some(10_000);
        c.recurring_cluster = c.last_cluster;
        c.last_repair = c.last_cluster;
        c.rtt = 60_000;
        c.parity_rows = 2;
        c.protection_until = 1_000_000;
        c.sent(1, 1000, 20_000).unwrap();
        c.feedback(report(1), 21_000).unwrap();
        assert!(c.burst_credit_us(21_000).is_some());
        // An old ACK cannot clear the extra gate even after the timer.
        c.feedback(report(1), 160_000).unwrap();
        assert!(c.burst_credit_us(160_000).is_some());
        c.sent(2, 1000, 170_000).unwrap();
        let mut partial = report(2);
        partial.ack.previous = 1;
        c.feedback(partial, 171_000).unwrap();
        assert!(c.burst_credit_us(171_000).is_some());
        c.sent(3, 1000, 180_000).unwrap();
        c.feedback(report(3), 181_000).unwrap();
        assert_eq!(c.burst_credit_us(181_000), None);
        assert!(c.burst_threshold(181_000).is_some());
        assert_eq!(c.parity_rows, 2);
    }

    #[test]
    fn burst_threshold_uses_unique_outstanding_nacks_and_recovers() {
        let mut c = Controller::new(100_000_000, 0).unwrap();
        for seq in 1..=5 {
            c.sent(seq, 1000, 0).unwrap();
        }
        let mut f = report(5);
        f.ack.previous = 0;
        f.missing = [1, 2, 3, 0, 0, 0, 0, 0];
        f.missing_count = 1;
        c.feedback(f, 5000).unwrap();
        assert_eq!(c.burst_threshold(5000), None);
        f.missing_count = 3;
        c.feedback(f, 6000).unwrap();
        assert_eq!(c.burst_threshold(6000), Some(32));
        c.feedback(f, 7000).unwrap();
        assert_eq!(c.protection_until, 2_006_000);
        assert_eq!(c.parity_rows(), 2);
        assert_eq!(c.burst_threshold(506_000), Some(48));
        assert_eq!(c.burst_threshold(1_006_000), None);
    }

    #[test]
    fn selective_loss_and_unseen_ack_ranges_are_separate_across_wrap() {
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.min_rtt = Some(5000);
        c.rtt = 5000;
        for seq in [u32::MAX - 1, u32::MAX, 0] {
            c.sent(seq, 1000, 0).unwrap();
        }
        let mut first = report(0);
        first.ack.previous = 0;
        first.missing[0] = u32::MAX;
        first.missing_count = 1;
        c.feedback(first, 5000).unwrap();
        c.feedback(first, 6000).unwrap();
        assert_eq!(c.evidence.nacked, 1);
        c.sent(1, 1000, 7000).unwrap();
        c.sent(100, 1000, 80_000).unwrap();
        c.feedback(report(100), 85_000).unwrap();
        assert_eq!(c.evidence.expired_nacks, 1);
        assert_eq!(c.evidence.holes, 1);
        assert_eq!(c.evidence.unseen, 1);
        assert!(c.pressure);
        c.sent(101, 1000, 200_000).unwrap();
        c.feedback(report(101), 205_000).unwrap();
        assert_eq!(c.rate, 3_500_000);
        assert_eq!(c.evidence.nacked, 0);
    }

    #[test]
    fn consecutive_exercised_windows_do_not_compound_full_loss_cuts_without_queueing() {
        let mut c = Controller::new(100_000_000, 0).unwrap();
        c.rate = c.cap;
        c.min_rtt = Some(2000);
        c.rtt = 2000;
        let mut expected = c.rate;
        for i in 0..6u32 {
            let at = 200_000 + u64::from(i) * 850_000;
            for k in 0..64 {
                c.sent(i * 64 + k, 1100, at + u64::from(k) * 50).unwrap();
            }
            c.pressure = true;
            c.evidence.expired_nacks = 1;
            c.feedback(report(i * 64 + 63), at + 5150).unwrap();
            expected = (u64::from(expected) * if i == 0 { 70 } else { 85 } / 100) as u32;
            assert_eq!(c.rate, expected);
        }
        assert!(c.rate > 30_000_000);
        c.pressure = true;
        c.evidence.holes = 1;
        c.sent(384, 1000, 5_300_000).unwrap();
        c.feedback(report(384), 5_302_000).unwrap();
        assert_eq!(c.rate, (u64::from(expected) * 90 / 100) as u32);
    }

    #[test]
    fn unsaturated_loss_eases_repeated_cuts_and_clean_delivery_recovers() {
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.rate = c.cap;
        for (seq, at) in [(0, 200_000), (1, 1_000_000)] {
            c.sent(seq, 1000, at - 5_000).unwrap();
            c.pressure = true;
            c.feedback(report(seq), at).unwrap();
        }
        assert_eq!(c.rate, 23_800_000);
        assert_eq!(c.recovery_ceiling, 40_000_000);
        c.ramp_bytes = 500_000;
        assert_eq!(c.growth(1_200_000, Some(5000)), 2_380_000);
        assert_eq!(c.growth(1_400_000, Some(5000)), 4_760_000);
        for sample in [None, Some(20_000)] {
            assert_eq!(c.growth(1_400_000, sample), 2_380_000);
        }
        c.repair_activity = true;
        assert_eq!(c.growth(1_400_000, Some(5000)), 2_380_000);
        c.repair_activity = false;
        c.last_repair = Some(1_390_000);
        assert_eq!(c.growth(1_400_000, Some(5000)), 2_380_000);
        c.last_repair = None;
        c.rate = 39_000_000;
        assert_eq!(c.growth(1_400_000, Some(5000)), 1_000_000);
        c.sent(2, 1000, 1_400_000).unwrap();
        c.tick(2_000_000);
        assert_eq!(c.recovery_ceiling, 0);
    }

    #[test]
    fn loss_bursts_coalesce_but_persistent_loss_and_send_pressure_cut_again() {
        let mut c = Controller::new(20_000_000, 0).unwrap();
        for (i, now) in [200_000u64, 400_000, 600_000, 900_000, 1_100_000]
            .into_iter()
            .enumerate()
        {
            c.sent(i as u32, 1000, now - 10_000).unwrap();
            let before = c.rate;
            c.pressure = true;
            if i == 4 {
                c.queued(10_000, now);
            }
            c.feedback(report(i as u32), now).unwrap();
            if matches!(i, 1 | 2) {
                assert_eq!(c.rate, before)
            } else {
                assert!(c.rate < before)
            }
        }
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
    #[test]
    fn selective_reports_are_bounded_and_only_request_transmitted_sequences() {
        let mut f = report(100);
        f.ack.previous = 0;
        f.missing = [1, 2, 0, 0, 0, 0, 0, 0];
        f.missing_count = 2;
        let wire = f.encode().unwrap();
        let decoded = Feedback::decode(&wire).unwrap();
        assert_eq!(decoded.nacks(), &[1, 2]);
        for count in [9, 255] {
            let mut bad = wire.clone();
            bad[18] = count;
            assert!(Feedback::decode(&bad).is_err());
        }
        assert!(Feedback {
            missing_count: 9,
            ..f
        }
        .encode()
        .is_err());
        assert!(Feedback {
            missing: [1; 8],
            ..f
        }
        .encode()
        .is_err());
        assert!(Feedback {
            missing: [100, 2, 0, 0, 0, 0, 0, 0],
            ..f
        }
        .encode()
        .is_err());
        let mut c = Controller::new(20_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        let unsent = Feedback {
            missing: [1, 0, 0, 0, 0, 0, 0, 0],
            missing_count: 1,
            ..report(0)
        };
        assert!(c.feedback(unsent, 10_000).is_err());
    }
    #[test]
    fn automatic_protection_and_audio_share_a_fixed_wire_cap_and_decay_on_clean_feedback() {
        let mut c = Controller::new(20_000_000, 0).unwrap();
        for i in 0..3 {
            c.sent(i, 1000, 0).unwrap();
        }
        let wire = c.wire_budget();
        let initial = c.bitrate();
        let mut lost = report(2);
        lost.ack.previous = 0;
        lost.missing = [0, 1, 0, 0, 0, 0, 0, 0];
        lost.missing_count = 2;
        c.feedback(lost, 10_000).unwrap();
        assert_eq!(c.parity_rows(), 2);
        assert!(c.bitrate() < initial);
        assert_eq!(c.wire_budget(), wire);
        c.audio_rate(1_843_200, 20_000);
        assert!(c.bitrate() < initial * 5 / 6);
        assert_eq!(c.wire_budget(), wire);
        let reserved = c.bitrate();
        c.tick(520_000);
        assert!(c.bitrate() > reserved);
        c.sent(3, 1000, 2_100_000).unwrap();
        c.feedback(report(3), 2_110_000).unwrap();
        assert_eq!(c.parity_rows(), 1);
        c.sent(4, 1000, 4_200_000).unwrap();
        c.feedback(report(4), 4_210_000).unwrap();
        assert_eq!(c.parity_rows(), 0);
        assert!(c.wire_budget() <= u64::from(c.cap) * 12 / 10);
    }
    #[test]
    fn vpn_bursts_with_intervening_clean_samples_do_not_compound() {
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.rate = c.cap;
        for seq in 0..80u32 {
            let at = u64::from(seq) * 100_000;
            c.sent(seq, 1000, at).unwrap();
            c.feedback(
                report(seq),
                at + if seq == 0 || seq % 2 == 1 {
                    10_000
                } else {
                    30_000
                },
            )
            .unwrap();
        }
        assert_eq!(c.rate, c.cap);
        c.parity_rows = 1;
        c.protection_cost(1000, 1000, 9_000_000);
        assert!(c.bitrate() > 36_000_000);
        c.protection_cost(950_000, 95_000, 9_100_000);
        c.protection_cost(1000, 1000, 9_200_000);
        assert!(c.bitrate() > 35_000_000);
    }
    #[test]
    fn application_limited_delivery_is_not_a_capacity_ceiling() {
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        c.feedback(report(0), 10_000).unwrap();
        c.delivery_bps = Some(100_000);
        c.queued(100_000, 200_000);
        for sequence in 1..=32 {
            c.sent(sequence, 1000, 200_000).unwrap();
        }
        c.feedback(report(32), 210_000).unwrap();
        assert_eq!(c.rate, 4_250_000); // The real queue signal still reduces the rate.
        assert!(c.bitrate() > 3_000_000); // Sparse content cannot collapse it to measured payload volume.
    }
    #[test]
    fn sparse_history_cannot_collapse_a_later_saturated_frame() {
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        c.feedback(report(0), 10_000).unwrap();
        for seq in 1..=32 {
            c.sent(seq, 1000, 200_000).unwrap();
        }
        c.feedback(report(32), 210_000).unwrap();
        assert_eq!(c.delivery_bps, None);
        assert_eq!(c.delivered_bytes, 0);
        // A subsequent frame spans an RTT and experiences real socket pressure.
        // It must use only its own exercised interval, not earlier sparse traffic.
        c.queued(100_000, 400_000);
        for seq in 33..=64 {
            c.sent(seq, 1000, 400_000 + u64::from(seq - 33) * 1000)
                .unwrap();
        }
        c.feedback(report(64), 441_000).unwrap();
        assert_eq!(c.delivery_bps, Some(32_000 * 8_000_000 / 41_000));
        assert_eq!(c.rate, 4_675_000);
        assert!(c.bitrate() > 4_000_000);
        // Losing the exercised workload also invalidates a previously valid estimate.
        c.sent(65, 1000, 450_000).unwrap();
        c.feedback(report(65), 460_000).unwrap();
        assert_eq!(c.delivery_bps, None);
    }
    #[test]
    fn fixed_qp_startup_uses_clean_delivered_windows_only() {
        let mut c = Controller::new(30_000_000, 0).unwrap();
        c.min_rtt = Some(2000);
        c.ramp_bytes = 100_000;
        assert_eq!(c.growth(1, Some(3000)), 500_000);
        c.start_fixed_qp(0);
        assert_eq!(c.growth(1, Some(3000)), 1_666_666);
        for sample in [None, Some(6000)] {
            assert_eq!(c.growth(1, sample), 500_000);
        }
        assert_eq!(c.growth(8_000_000, Some(3000)), 500_000);
        c.ramp_bytes = 100;
        assert_eq!(c.growth(1, Some(3000)), 500_000);
    }
    #[test]
    fn rejected_keys_reopen_a_paced_path_without_new_acks() {
        let mut c = Controller::new(30_000_000, 0).unwrap();
        c.rate = 1_500_000;
        let fits =
            |c: &Controller| frame_budget_10ms(270_000, 1068, c.wire_budget(), 17_152).is_ok();
        assert!(!fits(&c));
        assert!(!c.key_rejected(0, |_| Ok(())));
        assert!(!c.key_rejected(249_999, |_| Ok(())));
        c.feedback_deadline = Some(300_000);
        assert!(!c.key_rejected(250_000, |_| Ok(())));
        c.feedback_deadline = None;
        c.pressure = true; // stale loss flags cannot require an ACK when no picture fits
        assert!(!c.key_rejected(250_001, |_| anyhow::bail!("pacer")));
        assert_eq!(c.rate, 1_500_000);
        assert!(c.key_rejected(250_002, |rate| {
            assert_eq!(rate, 3_600_000);
            Ok(())
        }));
        assert!(fits(&c));
        c.key_admitted();
        assert!(!c.key_rejected(900_000, |_| Ok(())));
        c.rate = 24_000_000;
        assert!(c.key_rejected(1_150_000, |_| Ok(())));
        assert_eq!(c.rate, c.cap);
        assert!(!c.key_rejected(1_400_000, |_| Ok(())));
    }
    #[test]
    fn sustained_delivery_still_limits_real_queue_pressure() {
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.rate = 40_000_000;
        c.rtt = 10_000;
        c.min_rtt = Some(10_000);
        c.delivery_bps = Some(20_000_000);
        c.queued(100_000, 200_000);
        for seq in 0..64 {
            c.sent(seq, 1000, 200_000 + u64::from(seq) * 1000).unwrap();
        }
        c.feedback(report(63), 273_000).unwrap();
        let measured = 64_000 * 8_000_000 / 73_000;
        let capacity = (20_000_000 * 3 + measured) / 4;
        assert_eq!(c.delivery_bps, Some(capacity));
        assert_eq!(u64::from(c.rate), capacity * 5 / 6);
        assert!(c.rate < 20_000_000);
    }
    #[test]
    fn retransmission_rtt_is_unknown_and_delivery_measurement_ignores_idle_batches() {
        let mut c = Controller::new(20_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        c.retransmitted(0);
        c.feedback(report(0), 100_000).unwrap();
        assert_eq!(c.rtt_us(), None);
        assert_eq!(c.inflight, 0);
        c.abandoned(1).unwrap();
        assert!(c.abandoned(1).is_err());
        c.feedback(report(1), 100_001).unwrap();
        assert_eq!(c.rtt_us(), None);
        for i in 2..34 {
            c.sent(i, 1000, 200_000).unwrap();
        }
        c.feedback(report(33), 230_000).unwrap();
        assert_eq!(
            c.delivery_bps, None,
            "one instantaneous burst is application-limited"
        );
        assert_eq!(c.inflight, 0);
        for i in 34..66 {
            c.sent(i, 1000, 5_000_000).unwrap();
        }
        c.feedback(report(65), 5_010_000).unwrap();
        assert_eq!(
            c.delivery_bps, None,
            "idle time is not a measured low-capacity path"
        );
        c.queued(100_000, 5_020_000);
        assert!(c.pacing_delay > 5_000);
    }
    #[test]
    fn variable_slice_protection_is_reserved_from_video_and_audio_updates_are_coalesced() {
        let mut c = Controller::new(20_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        let mut feedback = report(0);
        feedback.request_idr = true;
        c.feedback(feedback, 1).unwrap();
        let wire = c.wire_budget();
        let before = c.bitrate();
        c.protection_cost(2000, 1900, 2);
        assert_eq!(
            c.bitrate(),
            before,
            "one short frame cannot halve the encoder target"
        );
        c.protection_cost(100_000, 30_000, 200_002);
        assert!(c.bitrate() < before);
        assert_eq!(c.wire_budget(), wire);
        c.audio_rate(160_000, 1000);
        let reserved = c.audio_bps;
        for now in 1001..1100 {
            c.audio_rate(200_000, now);
            assert_eq!(c.audio_bps, reserved);
        }
        c.audio_rate(200_000, 201_000);
        assert!(c.audio_bps >= reserved);
        assert!(c.bitrate() >= 100_000);
    }
}

#[cfg(test)]
mod jitter_tests {
    #[test]
    fn impossible_ack_wait_does_not_create_a_near_zero_rtt_baseline() {
        use super::*;
        let mut c = Controller::new(40_000_000, 0).unwrap();
        for (sequence, delay) in [(0, 15_000), (1, 10_000)] {
            let at = u64::from(sequence) * 100_000;
            c.sent(sequence, 1000, at).unwrap();
            let mut feedback = super::tests::report(sequence);
            feedback.delay_us = delay;
            c.feedback(feedback, at + 10_000).unwrap();
            assert_eq!(c.rtt_us(), None);
            assert_eq!(c.min_rtt, None);
            assert_eq!(c.inflight, 0); // ACK delivery itself remains usable.
        }
        c.sent(2, 1000, 200_000).unwrap();
        let mut feedback = super::tests::report(2);
        feedback.delay_us = 1000;
        c.feedback(feedback, 211_000).unwrap();
        assert_eq!(c.min_rtt, Some(10_000));
        assert_eq!(c.rtt_us(), Some(10_000));
        for sequence in 3..15 {
            let at = u64::from(sequence) * 210_000;
            c.sent(sequence, 1000, at).unwrap();
            let before = c.rate;
            c.feedback(super::tests::report(sequence), at + 10_000)
                .unwrap();
            assert!(c.rate >= before);
        }
    }
    #[test]
    fn one_fast_tail_packet_does_not_hide_sustained_send_pressure() {
        use super::*;
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        c.feedback(super::tests::report(0), 10_000).unwrap();
        c.rate = c.cap;
        for _ in 0..32 {
            c.queued(10_000, 200_000);
            c.queued(20, 200_001); // A small fast parity/retry can be last.
        }
        assert!(c.pacing_delay < 5_000); // EWMA phase is not the window mean.
        c.sent(1, 1000, 200_001).unwrap();
        c.feedback(super::tests::report(1), 210_001).unwrap();
        assert_eq!(c.rate, 34_000_000);
        assert_eq!((c.pacing_sum, c.pacing_sends), (0, 0));
    }
    #[test]
    fn one_send_outlier_does_not_dominate_a_clean_busy_window() {
        use super::*;
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        c.feedback(super::tests::report(0), 10_000).unwrap();
        c.rate = c.cap;
        for _ in 0..63 {
            c.queued(20, 200_000);
        }
        c.queued(100_000, 200_001);
        c.sent(1, 1000, 200_001).unwrap();
        c.feedback(super::tests::report(1), 210_001).unwrap();
        assert_eq!(c.rate, c.cap);
    }
    #[test]
    fn a_fresh_clean_send_after_idle_does_not_resurrect_old_window_pressure() {
        use super::*;
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        c.feedback(super::tests::report(0), 10_000).unwrap();
        c.rate = c.cap;
        c.queued(100_000, 200_000);
        c.queued(20, 500_000);
        assert_eq!((c.pacing_sum, c.pacing_sends), (20, 1));
        c.sent(1, 1000, 500_000).unwrap();
        c.feedback(super::tests::report(1), 510_000).unwrap();
        assert_eq!(c.rate, c.cap);
    }
    #[test]
    fn one_slow_send_cannot_keep_cutting_rate_after_clean_sends() {
        use super::*;
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        c.feedback(super::tests::report(0), 10_000).unwrap();
        c.rate = c.cap;
        c.queued(100_000, 200_000);
        c.sent(1, 1000, 200_000).unwrap();
        c.feedback(super::tests::report(1), 210_000).unwrap();
        assert_eq!(c.rate, 34_000_000); // Fresh real backpressure still responds.
        for sequence in 2..12 {
            let at = u64::from(sequence) * 210_000;
            c.queued(20, at);
            c.sent(sequence, 1000, at).unwrap();
            let before = c.rate;
            c.feedback(super::tests::report(sequence), at + 10_000)
                .unwrap();
            assert!(
                c.rate >= before,
                "a stale send EWMA must not collapse sparse content"
            );
        }
        assert_eq!(c.rate, c.cap);
    }
    #[test]
    fn expired_send_measurement_is_unknown_while_fresh_pressure_still_reduces() {
        use super::*;
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        c.feedback(super::tests::report(0), 10_000).unwrap();
        c.rate = c.cap;
        c.queued(100_000, 200_000);
        c.sent(1, 1000, 500_000).unwrap();
        c.feedback(super::tests::report(1), 510_000).unwrap();
        assert_eq!(c.rate, c.cap);
        c.queued(100_000, 800_000);
        c.sent(2, 1000, 800_000).unwrap();
        c.feedback(super::tests::report(2), 810_000).unwrap();
        assert_eq!(c.rate, 34_000_000);
        assert!(c.wire_budget() <= u64::from(c.cap) * 12 / 10);
    }
    #[test]
    fn a_transient_rtt_excursion_holds_rate_until_clean_feedback_clears_it() {
        use super::*;
        let mut c = Controller::new(40_000_000, 0).unwrap();
        c.sent(0, 1000, 0).unwrap();
        c.feedback(super::tests::report(0), 10_000).unwrap();
        let before = c.rate;
        c.sent(1, 1000, 210_000).unwrap();
        c.feedback(super::tests::report(1), 410_000).unwrap();
        assert_eq!(c.rate, before);
        assert!(c.queue_since.is_some());
        for seq in 2..34 {
            let at = 500_000 + u64::from(seq - 2) * 10_000;
            c.sent(seq, 1000, at).unwrap();
            c.feedback(super::tests::report(seq), at + 10_000).unwrap();
        }
        assert!(c.rate >= before);
        assert_eq!(c.queue_since, None);
    }
}

#[cfg(test)]
mod link_tests {
    use super::{tests::report, *};
    use crate::negotiation::{Hello, AV1, FEATURE_LINK, H264, HEVC};
    fn observed(medium: Medium, scan: bool, discards: bool, recovered: u8) -> Observation {
        Observation {
            local: Signal::default(),
            remote: Some(Signal {
                medium,
                scan,
                discards,
                recovered,
            }),
        }
    }

    #[test]
    fn scan_resumption_only_shortens_idr_backoff_after_verified_delivery() {
        for medium in [Medium::Wifi, Medium::Wired, Medium::Unknown] {
            let mut c = Controller::new(50_000_000, 0).unwrap();
            c.path.observe(observed(medium, true, false, 0), 1, None);
            c.recovery.sample(1, 4_000, Some(3_000));
            assert_eq!(c.restored_delivery(1), None);
            c.recovery.sample(120_001, 116_000, Some(3_000));
            c.recovery.sample(125_001, 4_000, Some(3_000));
            assert_eq!(c.restored_delivery(129_001), None);
            c.recovery.sample(129_000, 4_000, Some(3_000));
            assert_eq!(c.restored_delivery(129_000), None);
            c.recovery.sample(129_001, 4_000, Some(3_000));
            assert_eq!(
                c.restored_delivery(129_001),
                (medium == Medium::Wifi).then_some(120_001)
            );
            assert_eq!(c.recovery.restored(129_001), None);
            assert_eq!(c.restored_delivery(139_002), None);
            c.recovery.sample(140_000, 23_000, Some(3_000));
            assert_eq!(c.restored_delivery(140_000), None);
            c.recovery.sample(142_000, 4_000, None);
            assert_eq!(c.recovery.scan_gap(142_000), None);
        }
    }

    #[test]
    fn late_remote_hint_preserves_a_gap_only_within_a_measured_feedback_rtt() {
        for (lag, expected) in [(0, true), (2_000, true), (2_001, false)] {
            let mut c = Controller::new(50_000_000, 0).unwrap();
            let base = Some(2_000);
            c.recovery.sample(0, 3_000, base);
            c.recovery.sample(100_000, 100_000, base);
            let hint = observed(Medium::Wifi, true, false, 0);
            c.path.observe(hint, 100_000 + lag, base);
            c.recovery.sample(103_000, 3_000, base);
            c.path.observe(hint, 105_000, base);
            c.recovery.sample(107_000, 3_000, base);
            assert_eq!(c.restored_delivery(107_000), expected.then_some(100_000));
        }
    }

    #[test]
    fn scan_late_notification_never_revives_old_gaps_or_idle_sources() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        c.recovery.sample(0, 3_000, Some(2_000));
        c.recovery.sample(100_000, 100_000, Some(2_000));
        c.path
            .observe(observed(Medium::Wifi, true, false, 0), 102_000, None);
        c.recovery.sample(103_000, 3_000, Some(2_000));
        c.recovery.sample(107_000, 3_000, Some(2_000));
        assert_eq!(c.recovery.scan_resume(107_000), Some(100_000));
        assert_eq!(c.restored_delivery(107_000), None);
        assert_eq!(c.recovery.scan_gap(600_001), None);
        c.path
            .observe(observed(Medium::Wifi, true, false, 0), 610_000, Some(2_000));
        for now in [615_000, 620_000, 625_000] {
            c.recovery.sample(now, 3_000, Some(2_000));
            assert_eq!(c.restored_delivery(now), None);
        }
    }

    #[test]
    fn interleaving_requires_a_recent_cluster_and_short_serialization() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        c.min_rtt = Some(3500);
        c.rtt = 4000;
        c.variation = 800;
        c.rate = c.cap;
        for medium in [Medium::Wifi, Medium::Wired] {
            c.path
                .observe(observed(medium, true, false, 0), 100, c.min_rtt);
            assert!(!c.stripe_budget(200, 16666, 1064, 57));
        }
        c.last_cluster = Some(210);
        assert!(c.stripe_budget(220, 16666, 1064, 57));
        assert!(!c.stripe_budget(220, 8333, 1064, 57));
        assert!(!c.stripe_budget(1_000_210, 16666, 1064, 57));
        c.rate = 12_000_000;
        assert!(!c.stripe_budget(230, 16666, 1064, 57));
        assert!(c.stripe_budget(230, 16666, 1064, 15));
        c.queue_since = Some(235);
        assert!(!c.stripe_budget(240, 16666, 1064, 15));
    }

    #[test]
    fn faster_return_after_repeated_stalls_needs_a_clean_active_link_and_a_ceiling() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        c.min_rtt = Some(3200);
        c.rtt = 4000;
        c.rate = 30_000_000;
        c.recovery_ceiling = 45_000_000;
        c.ramp_bytes = 500_000;
        c.last_loss_cut = Some(150_000);
        c.last_repair = Some(200_000);
        let now = 650_000;
        assert_eq!(c.growth(now, Some(4100)), 6_000_000);
        for (t, rtt) in [
            (0, 4000),
            (100_000, 100_000),
            (200_000, 100_000),
            (630_000, 4500),
            (631_000, 4000),
            (now, 4000),
        ] {
            c.recovery.sample(t, rtt, c.min_rtt);
        }
        assert_eq!(c.growth(now, Some(4100)), 10_000_000);
        c.recovery_ceiling = 32_000_000;
        assert_eq!(c.growth(now, Some(4100)), 2_000_000);
        c.recovery_ceiling = 45_000_000;
        c.variation = 2500;
        assert_eq!(c.growth(now, Some(4100)), 6_000_000);
        c.repair_activity = true;
        assert_eq!(c.growth(now, Some(4100)), 3_000_000);
    }
    #[test]
    fn parity_cost_only_relaxes_after_observed_quiet_and_returns_on_recovery() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        c.min_rtt = Some(3500);
        c.rtt = 4500;
        c.variation = 1000;
        c.parity_rows = 2;
        c.last_cluster = Some(500_000);
        let sample = observed(Medium::Wifi, false, false, 0);
        c.path.observe(sample, 0, c.min_rtt);
        for _ in 0..64 {
            c.parity_sent();
        }
        assert_eq!(c.unit_rows(540_000, 32, false, 16_666), 2);
        c.path.observe(sample, 540_000, c.min_rtt);
        assert_eq!(c.unit_rows(540_000, 32, false, 16_666), 1);
        c.last_cluster = Some(520_000);
        assert_eq!(c.unit_rows(540_000, 4, false, 16_666), 1);
        assert_eq!(c.unit_rows(540_000, 4, true, 16_666), 2);
        assert_eq!(c.unit_rows(540_000, 5, false, 16_666), 2);
        assert_eq!(c.unit_rows(540_000, 4, false, 12_000), 2);
        c.last_cluster = Some(500_000);
        assert_eq!(c.unit_rows(540_000, 32, true, 16_666), 2);
        assert_eq!(c.unit_rows(540_000, 32, false, 6000), 2);
        c.last_cluster = Some(545_000);
        assert_eq!(c.unit_rows(545_001, 32, false, 16_666), 2);
        c.last_fresh_hole = Some(570_000);
        assert_eq!(c.unit_rows(580_000, 32, false, 16_666), 2);
        assert_eq!(c.unit_rows(610_000, 32, false, 16_666), 1);
        c.path
            .observe(observed(Medium::Wifi, false, false, 1), 610_001, c.min_rtt);
        assert_eq!(c.unit_rows(610_001, 32, false, 16_666), 2);
    }

    #[test]
    fn optional_reports_require_both_peers_and_exact_lengths() {
        let new = Hello::implemented();
        let mut old = new.clone();
        old.features.retain(|f| f.id != FEATURE_LINK);
        for codec in [AV1, H264, HEVC] {
            for (sender, peer, wanted) in
                [(&new, &new, true), (&new, &old, false), (&old, &new, false)]
            {
                assert_eq!(
                    sender
                        .negotiate(peer, codec)
                        .unwrap()
                        .features
                        .contains(&FEATURE_LINK),
                    wanted
                );
            }
        }
        let mut ack = report(123);
        ack.ack.previous = 0;
        ack.missing_count = 8;
        ack.missing = [1, 2, 3, 4, 5, 6, 7, 8];
        let legacy = ack.encode().unwrap();
        assert_eq!(legacy.len(), 51);
        assert!(Feedback::decode_with(&legacy, true).unwrap().1.is_none());
        for medium in [Medium::Unknown, Medium::Wifi, Medium::Other, Medium::Wired] {
            let info = observed(medium, medium == Medium::Wifi, true, 255).remote;
            let wire = ack.encode_with(info).unwrap();
            assert_eq!(wire.len(), 53);
            assert!(Feedback::decode(&wire).is_err());
            let (decoded, signal) = Feedback::decode_with(&wire, true).unwrap();
            assert_eq!(signal, info);
            assert_eq!(decoded.encode().unwrap(), legacy);
            for n in 0..wire.len() {
                assert!(Feedback::decode_with(&wire[..n], true).is_err());
            }
            let mut bad = wire;
            for flags in [4, 5, 7, 16, 128] {
                bad[51] = flags;
                assert!(Feedback::decode_with(&bad, true).is_err());
            }
        }
        assert!(ack
            .encode_with(observed(Medium::Wired, true, false, 1).remote)
            .is_err());
    }

    #[test]
    fn clean_links_keep_the_same_rate_protection_and_burst_schedule() {
        for delay in [650, 8_000, 48_000] {
            let mut legacy = Controller::new(50_000_000, 0).unwrap();
            let mut wifi = Controller::new(50_000_000, 0).unwrap();
            let mut wired = Controller::new(50_000_000, 0).unwrap();
            for seq in 1..=600 {
                let sent = u64::from(seq) * 16_667;
                let now = sent + delay;
                for c in [&mut legacy, &mut wifi, &mut wired] {
                    c.sent(seq, 1100, sent).unwrap();
                }
                legacy.feedback(report(seq), now).unwrap();
                // Unrelated scans or other apps' drops cannot shape a clean path.
                wifi.feedback_on(
                    report(seq),
                    now,
                    Some(seq),
                    observed(Medium::Wifi, seq % 60 == 0, seq % 90 == 0, 0),
                )
                .unwrap();
                wired
                    .feedback_on(
                        report(seq),
                        now,
                        Some(seq),
                        observed(Medium::Wired, false, false, 0),
                    )
                    .unwrap();
                for c in [&wifi, &wired] {
                    assert_eq!(
                        (c.bitrate(), c.wire_budget(), c.rtt_us()),
                        (legacy.bitrate(), legacy.wire_budget(), legacy.rtt_us())
                    );
                    assert_eq!(c.unit_rows(now, 60, false, 16_667), 0);
                    assert_eq!(c.burst_credit_us(now), None);
                    assert_eq!(c.burst_threshold(now), None);
                }
            }
        }
    }

    #[test]
    fn repaired_packets_hold_only_existing_protection_and_expire_even_after_replay() {
        let mut c = Controller::new(10_000_000, 0).unwrap();
        let obs = observed(Medium::Wifi, false, false, 2);
        assert!(c.feedback_on(report(9), 100, Some(0), obs).is_err());
        assert_eq!(c.path.fec_until, 0);
        c.sent(1, 1100, 0).unwrap();
        c.feedback_on(report(1), 1000, Some(u32::MAX), obs).unwrap();
        assert_eq!(c.parity_rows(), 0);
        assert_eq!(c.path.recovered, 2);
        c.parity_rows = 1;
        c.protection_until = 2000;
        c.sent(2, 1100, 2000).unwrap();
        c.feedback_on(report(2), 3000, Some(0), obs).unwrap();
        assert_eq!(c.protection_until, 503_000);
        for seq in [u32::MAX, 0] {
            c.feedback_on(report(2), 100_000, Some(seq), obs).unwrap();
            assert_eq!(c.path.recovered, 4);
        }
        c.feedback(report(2), 503_000).unwrap();
        assert_eq!(c.parity_rows(), 0);
        assert!(!c.pressure);
    }

    #[test]
    fn repeated_unique_edge_losses_only_redistribute_existing_splits() {
        for (where_lost, credit) in [
            (Position::Head, 1500),
            (Position::Body, 2000),
            (Position::Tail, 2500),
        ] {
            let mut c = Controller::new(50_000_000, 0).unwrap();
            for (first, now) in [(1, 100_000), (4, 200_000)] {
                for seq in first..first + 3 {
                    c.sent_at_position(seq, 1100, now - 900, where_lost)
                        .unwrap();
                }
                let mut f = report(first + 2);
                f.ack.previous = 0;
                f.missing[..2].copy_from_slice(&[first, first + 1]);
                f.missing_count = 2;
                c.feedback(f, now).unwrap();
                c.feedback(f, now).unwrap();
                if first == 1 {
                    assert_eq!(c.burst_credit_us(now), None);
                    assert_eq!(c.path.lost.iter().sum::<u32>(), 2);
                }
            }
            assert_eq!(c.burst_credit_us(200_000), Some(credit));
            assert_eq!(c.burst_credit_us(700_000), None);
        }
    }

    #[test]
    fn wan_growth_is_bounded_by_previous_rate_and_fresh_clean_delivery() {
        let mut c = Controller::new(50_000_000, 0).unwrap();
        c.min_rtt = Some(50_000);
        c.rtt = 53_000;
        c.last_loss_cut = Some(100_000);
        c.recovery_ceiling = 5_800_000;
        c.ramp_bytes = 100_000;
        assert_eq!(c.growth(499_999, Some(54_000)), 500_000);
        assert_eq!(c.growth(500_000, Some(54_000)), 800_000);
        assert_eq!(c.growth(500_000, Some(56_000)), 500_000);
        c.rtt = 60_000;
        assert_eq!(c.growth(500_000, Some(54_000)), 500_000);
        c.rtt = 51_000;
        c.path
            .observe(observed(Medium::Other, false, true, 0), 500_000, c.min_rtt);
        assert_eq!(c.growth(500_000, Some(54_000)), 500_000);
        assert_eq!(c.growth(1_500_000, Some(54_000)), 800_000);
        assert_eq!(c.growth(5_000_000, Some(54_000)), 500_000);
    }

    #[test]
    fn wifi_rebound_needs_recent_losses_and_clean_delivery() {
        for medium in [Medium::Wifi, Medium::Wired, Medium::Unknown] {
            let mut c = Controller::new(50_000_000, 0).unwrap();
            let now = 650_000;
            c.rate = 30_000_000;
            c.min_rtt = Some(5500);
            c.rtt = 6200;
            c.variation = 1200;
            c.recovery_ceiling = 45_000_000;
            c.last_loss_cut = Some(100_000);
            c.last_cluster = Some(140_000);
            c.ramp_bytes = 500_000;
            c.path
                .observe(observed(medium, false, false, 0), now, c.min_rtt);
            assert!(!c.wifi_progress(now));
            c.recovery.sample(now, 6100, c.min_rtt);
            assert_eq!(c.wifi_progress(now), medium == Medium::Wifi);
            c.queue_since = Some(now);
            assert!(!c.wifi_progress(now));
            c.queue_since = None;
            assert_eq!(c.growth(now, Some(6000)), 6_000_000);
            c.evidence.reports = 24;
            c.evidence.clean_bytes = 500_000;
            assert_eq!(
                c.growth(now, Some(6000)),
                if medium == Medium::Wifi {
                    10_000_000
                } else {
                    6_000_000
                }
            );
            c.evidence.unseen = 1;
            assert_eq!(c.growth(now, Some(6000)), 6_000_000);
            c.parity_rows = 2;
            assert!(!c.protect_wifi_key(now, false, 2));
            c.last_cluster = Some(now);
            assert!(!c.protect_wifi_key(now, false, 1));
            assert_eq!(c.protect_wifi_key(now, false, 2), medium == Medium::Wifi);
            assert!(c.protect_wifi_key(now, true, 2));
            assert!(!c.protect_wifi_key(now + 100_000, true, 2));
        }
    }

    #[test]
    fn bounded_reordering_needs_direct_late_evidence() {
        let mut e = Evidence {
            holes: 6,
            reports: 32,
            clean_bytes: 500_000,
            late_without_retry: 3,
            ..Default::default()
        };
        assert!(e.reordered_wifi(Some(7200), Some(5300)));
        assert!(!e.reordered_wifi(Some(7400), Some(5300)));
        assert!(!e.reordered_wifi(None, Some(5300)));
        e.unseen = 1;
        assert!(!e.reordered_wifi(Some(7200), Some(5300)));
        e.unseen = 0;
        e.late_without_retry = 2;
        assert!(!e.reordered_wifi(Some(7200), Some(5300)));
    }

    #[test]
    fn measured_wifi_cluster_eases_only_the_first_unqueued_cut() {
        for (medium, recent, delay, previous, expected) in [
            (Medium::Wifi, true, 0, None, 42_500_000),
            (Medium::Wired, true, 0, None, 35_000_000),
            (Medium::Wifi, false, 0, None, 35_000_000),
            (Medium::Wifi, true, 6000, None, 35_000_000),
            (Medium::Wifi, true, 0, Some(1_000_000), 35_000_000),
        ] {
            let mut c = Controller::new(50_000_000, 3_000_000).unwrap();
            c.rate = c.cap;
            c.min_rtt = Some(1815);
            c.rtt = 3800;
            c.pressure = true;
            c.last_loss_cut = previous;
            c.last_cluster = recent.then_some(3_100_000);
            c.evidence = Evidence {
                reports: 40,
                holes: 4,
                expired_nacks: 25,
                clean_bytes: 1_266_307,
                ..Default::default()
            };
            c.sent(1, 1100, 3_196_839).unwrap();
            c.queued(delay, 3_199_000);
            c.feedback_on(
                report(1),
                3_200_000,
                Some(1),
                observed(medium, false, false, 0),
            )
            .unwrap();
            assert_eq!(c.rate, expected);
            assert!(!c.path.wifi(5_700_000, Medium::Wired));
            assert!(c.path.wifi(5_700_000, Medium::Wifi));
        }
    }

    #[test]
    fn radio_loss_exception_requires_fresh_bounded_evidence() {
        let mut ev = Evidence {
            expired_nacks: 32,
            reports: 24,
            clean_bytes: 1_024_000,
            ..Default::default()
        };
        assert!(ev.radio_burst(Some(4800), Some(1800)));
        for (r, base) in [
            (None, Some(1800)),
            (Some(0), Some(1800)),
            (Some(4801), Some(1800)),
            (Some(6100), Some(6000)),
            (Some(2500), None),
        ] {
            assert!(!ev.radio_burst(r, base));
        }
        ev.clean_bytes -= 1;
        assert!(!ev.radio_burst(Some(3000), Some(1800)));
        ev.clean_bytes *= 2;
        ev.holes = 1;
        assert!(!ev.radio_burst(Some(3000), Some(1800)));
        ev.holes = 0;
        ev.unseen = 1;
        assert!(!ev.radio_burst(Some(3000), Some(1800)));
    }

    #[test]
    fn scan_overlap_needs_original_delivery_and_cannot_override_congestion() {
        let mut ev = Evidence {
            expired_nacks: 2,
            reports: 20,
            clean_bytes: 300_000,
            ..Default::default()
        };
        assert!(ev.scan_burst(Some(12_000), Some(10_000)));
        assert!(!ev.scan_burst(None, Some(10_000)));
        assert!(!ev.scan_burst(Some(15_000), Some(10_000)));
        ev.unseen = 1;
        assert!(!ev.scan_burst(Some(12_000), Some(10_000)));
        for (scan, pressure, percent) in [(false, false, 70), (true, false, 85), (true, true, 70)] {
            let mut c = Controller::new(50_000_000, 0).unwrap();
            c.pressure = true;
            c.evidence = Evidence {
                expired_nacks: 2,
                reports: 20,
                clean_bytes: 300_000,
                ..Default::default()
            };
            if pressure {
                c.queued(10_000, 199_000);
            }
            c.sent(1, 1100, 190_000).unwrap();
            c.feedback_on(
                report(1),
                200_000,
                Some(1),
                observed(Medium::Wifi, scan, false, 0),
            )
            .unwrap();
            assert_eq!(c.rate, 50_000 * percent);
        }
    }
}
