//! Advisory path observations. Never change routes or infer loss from an
//! adapter type, a scan notification or an interface-wide counter alone.
#[cfg(all(target_os = "linux", feature = "linux-client"))]
mod linux;
#[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
pub(crate) mod monitor;
#[cfg(any(test, all(target_os = "linux", feature = "linux-client")))]
mod netlink;
#[cfg(windows)]
mod windows;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Medium {
    #[default]
    Unknown = 0,
    Wired = 1,
    Wifi = 2,
    Other = 3,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Signal {
    pub medium: Medium,
    pub scan: bool,
    pub discards: bool,
    pub recovered: u8,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Observation {
    pub local: Signal,
    pub remote: Option<Signal>,
}

// Relative times in one clock domain. A single stall, a normal WAN RTT,
// or a scan notification on its own is never a series of interruptions.
#[derive(Default)]
pub(crate) struct Interruptions {
    last: Option<u64>,
    repeated: bool,
}

impl Interruptions {
    pub(crate) fn record(&mut self, now: u64, gap: u64) {
        if !(80_000..=180_000).contains(&gap) {
            return;
        }
        let age = self.last.and_then(|t| now.checked_sub(t));
        if age.is_some_and(|dt| dt < 80_000) {
            return;
        }
        self.repeated = age.is_some_and(|dt| dt <= 800_000);
        self.last = Some(now);
    }

    pub(crate) fn recent(&self, now: u64) -> Option<u64> {
        self.last
            .filter(|&t| self.repeated && now >= t && now - t <= 800_000)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Position {
    #[default]
    Unknown,
    Head,
    Body,
    Tail,
}

#[cfg(any(all(windows, feature = "host-capture"), test))]
impl Position {
    pub fn of(index: u16, count: u16, first: bool, last: bool) -> Self {
        if count < 16 || index >= count {
            return Self::Unknown;
        }
        let edge = count / 4;
        if first && index < edge {
            Self::Head
        } else if last && index >= count - edge {
            Self::Tail
        } else {
            Self::Body
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Condition {
    Unremarkable,
    Repaired,
    Burst,
    ScanOverlap,
    Discards,
    Congested,
}

#[derive(Default)]
pub(crate) struct Path {
    peer: Medium,
    expires: u64,
    scan_at: Option<u64>,
    discard_until: u64,
    pub fec_until: u64,
    #[cfg(any(all(windows, feature = "host-capture"), test))]
    pub fec_sample: FecSample,
    pub recovered: u32,
    pub lost: [u32; 3],
    edge: Position,
    edge_until: u64,
}

// Receiver totals are positive evidence of recovery. No report is
// unknown. Only compare actual transmissions between fresh reports.
#[cfg(any(all(windows, feature = "host-capture"), test))]
#[derive(Default)]
pub(crate) struct FecSample {
    start: Option<u64>,
    sent: u16,
    cautious_until: u64,
}

#[cfg(any(all(windows, feature = "host-capture"), test))]
impl FecSample {
    pub fn sent(&mut self) {
        self.sent = self.sent.saturating_add(1);
    }

    fn observe(&mut self, now: u64, recovered: u8) {
        if recovered != 0 {
            *self = Self::default();
            return;
        }
        if let Some(start) = self.start {
            let age = now.saturating_sub(start);
            if age < 250_000 {
                return;
            }
            if age <= 1_500_000 && self.sent >= 64 {
                self.cautious_until = now.saturating_add(1_000_000);
            }
        }
        self.start = Some(now);
        self.sent = 0;
    }

    pub fn low_yield(&self, now: u64) -> bool {
        now < self.cautious_until
    }
}

impl Path {
    pub(crate) fn recent_scan(&self, at: u64) -> bool {
        // Also queried at a historical delivery gap. A later notification
        // cannot establish that the earlier gap overlapped a scan.
        self.scan_at
            .and_then(|start| at.checked_sub(start))
            .is_some_and(|age| age < 500_000)
    }

    pub fn observe(&mut self, observation: Observation, now: u64) {
        let local = observation.local;
        if let Some(remote) = observation.remote {
            #[cfg(any(all(windows, feature = "host-capture"), test))]
            self.fec_sample.observe(now, remote.recovered);
            self.peer = remote.medium;
            self.expires = now.saturating_add(2_500_000);
            if remote.recovered != 0 {
                self.recovered = self.recovered.saturating_add(u32::from(remote.recovered));
                self.fec_until = now.saturating_add(500_000);
            }
        }
        let remote = observation.remote.unwrap_or_default();
        if (local.scan && local.medium == Medium::Wifi)
            || (remote.scan && remote.medium == Medium::Wifi)
        {
            self.scan_at = Some(now);
            log::info!(target:crate::diagnostics::TARGET,
                "wifi_scan hint_received local={} peer={}", local.scan, remote.scan);
        }
        if local.discards || remote.discards {
            self.discard_until = now.saturating_add(1_000_000);
        }
    }

    pub fn wifi(&self, now: u64, local: Medium) -> bool {
        local == Medium::Wifi || (now < self.expires && self.peer == Medium::Wifi)
    }

    pub fn record(&mut self, position: Position) {
        if position != Position::Unknown {
            let count = &mut self.lost[position as usize - 1];
            *count = count.saturating_add(1);
        }
    }

    pub fn evaluate(
        &mut self,
        now: u64,
        local: Medium,
        pressure: bool,
        queued: bool,
        burst: bool,
    ) -> Condition {
        use Condition::*;
        let condition = if queued {
            Congested
        } else if pressure || burst {
            if now < self.discard_until {
                Discards
            } else if self.recent_scan(now) {
                ScanOverlap
            } else {
                Burst
            }
        } else if self.recovered > 0 {
            Repaired
        } else {
            Unremarkable
        };
        let [head, body, tail] = self.lost;
        // Only tune the distribution within an existing split on repeated
        // bursts. Never initiate a split or extend its deadline here.
        if queued {
            self.edge = Position::Unknown;
        } else if burst && (head >= 2 || tail >= 2) {
            self.edge = if head > body.saturating_add(tail) {
                Position::Head
            } else if tail > body.saturating_add(head) {
                Position::Tail
            } else {
                Position::Body
            };
            self.edge_until = now.saturating_add(500_000);
        }
        if condition != Unremarkable || self.lost != [0; 3] {
            let credit_delta = self.credit(now, 2000) as i64 - 2000;
            let peer = if now < self.expires {
                self.peer
            } else {
                Medium::Unknown
            };
            log::info!(target:crate::diagnostics::TARGET,"link_window condition={condition:?} burst_credit_delta_us={credit_delta} local={local:?} peer={peer:?} fec_recovered={} nack_head={head} nack_body={body} nack_tail={tail} scan_recent={} discards_recent={}",self.recovered,self.recent_scan(now),now<self.discard_until);
        }
        self.recovered = 0;
        self.lost = [0; 3];
        condition
    }

    pub fn credit(&self, now: u64, normal: u64) -> u64 {
        match self.edge {
            Position::Head if now < self.edge_until => normal.saturating_sub(500),
            Position::Tail if now < self.edge_until => normal.saturating_add(500),
            _ => normal,
        }
    }

    // Only re-open a previously exercised WAN rate. Demand fresh delivery
    // near the baseline, without recent FEC or local discard evidence.
    pub fn wan_clean(&self, now: u64, base: u64, sample: u64, smoothed: u64) -> bool {
        let limit = base.saturating_add((base / 10).min(6_000));
        base >= 30_000
            && sample <= limit
            && smoothed <= limit
            && now >= self.fec_until
            && now >= self.discard_until
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interruptions_require_two_distinct_bounded_stalls_and_expire() {
        let mut i = Interruptions::default();
        for gap in [79_999, 180_001, 0] {
            i.record(95_000, gap);
        }
        i.record(200_000, 120_000);
        i.record(205_000, 125_000);
        assert_eq!(i.recent(205_000), None);
        i.record(1_000_001, 80_000);
        assert_eq!(i.recent(1_000_001), None);
        i.record(1_200_001, 180_000);
        assert_eq!(i.recent(1_200_000), None);
        assert_eq!(i.recent(2_000_001), Some(1_200_001));
        assert_eq!(i.recent(2_000_002), None);
    }
    #[test]
    fn fec_sample_needs_fresh_observations_and_stops_on_recovery() {
        let mut sample = FecSample::default();
        sample.observe(0, 0);
        for _ in 0..63 {
            sample.sent();
        }
        sample.observe(250_000, 0);
        assert!(!sample.low_yield(250_000));
        for _ in 0..64 {
            sample.sent();
        }
        sample.observe(1_750_001, 0);
        assert!(!sample.low_yield(1_750_001));
        for _ in 0..64 {
            sample.sent();
        }
        sample.observe(1_900_000, 0);
        assert!(!sample.low_yield(1_900_000));
        sample.observe(2_000_001, 0);
        assert!(sample.low_yield(3_000_000));
        assert!(!sample.low_yield(3_000_001));
        sample.observe(2_000_002, 1);
        assert!(!sample.low_yield(2_000_002));
    }

    #[test]
    fn edges_require_enough_packets_and_the_correct_subframe() {
        assert_eq!(Position::of(0, 15, true, true), Position::Unknown);
        assert_eq!(Position::of(16, 16, true, true), Position::Unknown);
        for i in 0..16 {
            let expected = match i {
                0..=3 => Position::Head,
                12.. => Position::Tail,
                _ => Position::Body,
            };
            assert_eq!(Position::of(i, 16, true, true), expected);
            assert_eq!(Position::of(i, 16, false, false), Position::Body);
        }
        assert_eq!(Position::of(0, 17, true, false), Position::Head);
        assert_eq!(Position::of(16, 17, false, true), Position::Tail);
    }
    #[test]
    fn scan_hint_only_covers_gaps_in_its_own_time_window() {
        let mut path = Path::default();
        assert!(!path.recent_scan(0));
        let mut hint = Observation {
            remote: Some(Signal {
                medium: Medium::Wired,
                scan: true,
                ..Signal::default()
            }),
            ..Observation::default()
        };
        path.observe(hint, 100);
        assert!(!path.recent_scan(101));
        hint.remote.as_mut().unwrap().medium = Medium::Wifi;
        path.observe(hint, 200);
        assert!(!path.recent_scan(199));
        assert!(path.recent_scan(200));
        assert!(path.recent_scan(500_199));
        assert!(!path.recent_scan(500_200));
    }

    #[test]
    fn correlated_events_expire_and_sender_pressure_takes_precedence() {
        use Condition::*;
        let mut path = Path::default();
        let wifi = Signal {
            medium: Medium::Wifi,
            scan: true,
            ..Signal::default()
        };
        path.observe(
            Observation {
                local: wifi,
                remote: None,
            },
            1,
        );
        assert_eq!(
            path.evaluate(10, Medium::Wifi, false, false, false),
            Unremarkable
        );
        assert_eq!(
            path.evaluate(20, Medium::Wifi, true, false, false),
            ScanOverlap
        );
        path.observe(
            Observation {
                local: Signal::default(),
                remote: Some(Signal {
                    discards: true,
                    recovered: 3,
                    ..wifi
                }),
            },
            30,
        );
        assert_eq!(
            path.evaluate(40, Medium::Wired, false, false, false),
            Repaired
        );
        assert_eq!(
            path.evaluate(50, Medium::Wired, true, false, false),
            Discards
        );
        assert_eq!(
            path.evaluate(60, Medium::Wired, true, true, true),
            Congested
        );
        assert_eq!(
            path.evaluate(3_000_000, Medium::Other, false, false, true),
            Burst
        );
        assert_eq!(
            path.evaluate(3_010_000, Medium::Other, false, false, false),
            Unremarkable
        );
        for position in [
            Position::Head,
            Position::Tail,
            Position::Head,
            Position::Tail,
        ] {
            path.record(position);
        }
        path.evaluate(3_020_000, Medium::Unknown, false, false, true);
        assert_eq!(path.credit(3_021_000, 2000), 2000);
    }
}
