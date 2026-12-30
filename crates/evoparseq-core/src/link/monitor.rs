#[cfg(target_os = "linux")]
use super::linux as os;
#[cfg(windows)]
use super::windows as os;
use super::Signal;
use futures_util::FutureExt;
use std::net::IpAddr;
use tokio::task::JoinHandle;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Reading {
    pub index: u32,
    pub medium: super::Medium,
    pub drops: Option<(u64, u64)>,
    pub scanning: Option<bool>,
}

impl Reading {
    fn signal(self, previous: Self) -> Signal {
        let delta = if self.index == previous.index && self.medium == previous.medium {
            self.drops
                .zip(previous.drops)
                .and_then(|((rx, tx), (old_rx, old_tx))| {
                    Some((rx.checked_sub(old_rx)?, tx.checked_sub(old_tx)?))
                })
        } else {
            None
        };
        let discards = delta.is_some_and(|(rx, tx)| rx != 0 || tx != 0);
        let scan = self.scanning == Some(true);
        if self.medium != previous.medium
            || self.index != previous.index
            || self.scanning.is_some() != previous.scanning.is_some()
            || self.drops.is_some() != previous.drops.is_some()
            || scan
            || discards
        {
            log::info!(target:crate::diagnostics::TARGET,"link_sample medium={:?} scan_event={:?} adapter_discards_rx_tx={delta:?}",self.medium,self.scanning);
        }
        Signal {
            medium: self.medium,
            scan,
            discards,
            recovered: 0,
        }
    }
}

// One outstanding lookup at most. The passive Linux listener can advance
// a feedback send at scan start. Sampling stays on existing ACK traffic.
#[derive(Default)]
pub(crate) struct Monitor {
    #[cfg(windows)]
    pause_bgscan: bool,
    ip: Option<IpAddr>,
    pub negotiated: bool,
    pub striped_fec: bool,
    next: u64,
    task: Option<JoinHandle<(os::Adapter, Reading)>>,
    adapter: Option<os::Adapter>,
    #[cfg(target_os = "linux")]
    scans: Option<os::ScanEvents>,
    #[cfg(target_os = "linux")]
    refresh_scan_at: Option<u64>,
    previous: Reading,
    sampled_at: Option<u64>,
    next_report: u64,
    pub recovered: u8,
}

impl Monitor {
    pub fn new(ip: Option<IpAddr>, features: &[u16]) -> Self {
        let negotiated = features.contains(&crate::negotiation::FEATURE_LINK);
        Self {
            ip: ip.filter(|_| negotiated),
            negotiated,
            striped_fec: negotiated && features.contains(&crate::negotiation::FEATURE_STRIPED_FEC),
            ..Self::default()
        }
    }

    #[cfg(windows)]
    pub fn with_scan_pause(mut self, enabled: bool) -> Self {
        self.pause_bgscan = enabled;
        self
    }

    pub fn scan_wake(&self) -> Option<&tokio::sync::Notify> {
        #[cfg(target_os = "linux")]
        {
            self.scans.as_ref().map(os::ScanEvents::wake)
        }
        #[cfg(windows)]
        {
            None
        }
    }

    pub fn pending_start(&self, now: u64, newest: Option<u64>) -> bool {
        #[cfg(target_os = "linux")]
        let pending = self
            .scans
            .as_ref()
            .is_some_and(os::ScanEvents::pending_start);
        #[cfg(windows)]
        let pending = false;
        pending
            && self.recent(now)
            && self.previous.medium == super::Medium::Wifi
            && newest
                .and_then(|t| now.checked_sub(t))
                .is_some_and(|age| age <= 100_000)
    }

    pub fn sample(&mut self, now: u64) -> Signal {
        #[cfg(target_os = "linux")]
        let fresh_edge = self.scans.is_some() && self.recent(now);
        #[cfg(windows)]
        let fresh_edge = true;
        let mut signal = self.sample_adapter(now);
        // Drain stale notifications too. An ordinary ACK which consumes
        // the start event also suppresses the corresponding expedited ACK.
        #[cfg(target_os = "linux")]
        let edge = self.scans.as_ref().is_some_and(os::ScanEvents::take);
        #[cfg(windows)]
        let edge = self.adapter.as_ref().is_some_and(os::Adapter::take_scan);
        if edge && fresh_edge && self.recent(now) && signal.medium == super::Medium::Wifi {
            signal.scan = true;
            log::info!(target:crate::diagnostics::TARGET,"link_sample medium=Wifi scan_event=true");
        }
        #[cfg(target_os = "linux")]
        {
            // The one-second adapter sample is slower than the 500 ms hint.
            // Refresh only on an ACK already going out, with no extra wakeup.
            if self.refresh_scan_at.is_some_and(|at| now >= at) {
                self.refresh_scan_at = None;
                signal.scan |= signal.medium == super::Medium::Wifi
                    && self.recent(now)
                    && self.scans.as_ref().and_then(os::ScanEvents::sample) == Some(true);
            }
            if signal.scan {
                // A first indication may itself fall in the scan blackout.
                // Repeat once on existing traffic if still active, then use
                // the usual cadence. Never transmit a synthetic ACK.
                let interval = if edge || !fresh_edge { 32_000 } else { 400_000 };
                self.refresh_scan_at = Some(now.saturating_add(interval));
            }
        }
        signal
    }

    fn sample_adapter(&mut self, now: u64) -> Signal {
        let mut signal = Signal {
            medium: self.previous.medium,
            ..Signal::default()
        };
        if now < self.next {
            return signal;
        }
        let Some(ip) = self.ip else {
            return signal;
        };
        if let Some(mut pending) = self.task.take() {
            match (&mut pending).now_or_never() {
                Some(Ok((adapter, reading))) => {
                    // Clear stale counter deltas and queued notifications
                    // first. The Linux listener also exposes a live level
                    // on this verified adapter, valid even after an idle gap.
                    let reading = self.fresh(reading, now);
                    #[cfg(target_os = "linux")]
                    let reading = {
                        self.scans = adapter.scan_events();
                        Reading {
                            scanning: self.scans.as_ref().and_then(os::ScanEvents::sample),
                            ..reading
                        }
                    };
                    signal = reading.signal(self.previous);
                    self.previous = reading;
                    self.adapter = Some(adapter);
                    self.next = now.saturating_add(980_000);
                    return signal;
                }
                Some(Err(_)) => {
                    #[cfg(target_os = "linux")]
                    {
                        self.scans = None;
                    }
                    self.ip = None;
                    self.previous = Reading::default();
                    return Signal::default();
                }
                None => {
                    self.task = Some(pending);
                    self.next = now.saturating_add(100_000);
                    return signal;
                }
            }
        }
        let adapter = self.adapter.take().unwrap_or_default();
        #[cfg(windows)]
        let pause = self.pause_bgscan;
        self.next = now.saturating_add(20_000);
        self.task = Some(tokio::task::spawn_blocking(move || {
            let mut adapter = adapter;
            #[cfg(windows)]
            adapter.set_scan_pause(pause);
            let reading = adapter.read(ip).unwrap_or_else(|| {
                adapter = os::Adapter::default();
                Reading::default()
            });
            (adapter, reading)
        }));
        signal
    }

    pub(crate) fn wifi(&self, now: u64) -> bool {
        self.ip.is_some() && self.previous.medium == super::Medium::Wifi && self.recent(now)
    }

    fn recent(&self, now: u64) -> bool {
        self.sampled_at
            .and_then(|last| now.checked_sub(last))
            .is_some_and(|age| age <= 1_500_000)
    }

    fn fresh(&mut self, mut reading: Reading, now: u64) -> Reading {
        if !self.recent(now) {
            self.previous = Reading::default();
            reading.scanning = reading.scanning.map(|_| false);
        }
        self.sampled_at = Some(now);
        reading
    }

    pub fn report(&mut self, now: u64) -> Option<Signal> {
        if !self.negotiated {
            return None;
        }
        let mut signal = self.sample(now);
        if self.recovered == 0
            && !signal.scan
            && !signal.discards
            && (now < self.next_report || signal.medium == super::Medium::Unknown)
        {
            return None;
        }
        self.next_report = now.saturating_add(1_000_000);
        signal.recovered = std::mem::take(&mut self.recovered);
        Some(signal)
    }
}

pub(super) fn unique(indices: impl Iterator<Item = u32>) -> Option<u32> {
    let mut indices = indices.filter(|i| *i != 0);
    let first = indices.next()?;
    indices.all(|i| i == first).then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{link::Medium, negotiation::FEATURE_LINK};
    #[test]
    fn missing_reset_and_unrelated_counters_are_unknown() {
        let base = Reading {
            index: 3,
            medium: Medium::Wifi,
            drops: Some((7, 8)),
            scanning: Some(false),
        };
        assert!(!base.signal(Reading::default()).discards);
        assert!(!base.signal(base).discards);
        assert!(
            !Reading {
                drops: Some((0, 0)),
                ..base
            }
            .signal(base)
            .discards
        );
        assert!(
            !Reading {
                index: 4,
                drops: Some((10, 20)),
                ..base
            }
            .signal(base)
            .discards
        );
        assert!(
            Reading {
                drops: Some((7, 9)),
                ..base
            }
            .signal(base)
            .discards
        );
        assert!(
            Reading {
                scanning: Some(true),
                ..base
            }
            .signal(base)
            .scan
        );
        assert_eq!(unique([0, 5, 5].into_iter()), Some(5));
        assert_eq!(unique([2, 5].into_iter()), None);
        assert_eq!(unique([0].into_iter()), None);
    }

    #[test]
    fn fast_and_periodic_observations_share_one_freshness_boundary() {
        let mut m = Monitor::default();
        assert!(!m.recent(0));
        m.fresh(Reading::default(), 100);
        assert!(!m.recent(99));
        assert!(m.recent(1_500_100));
        assert!(!m.recent(1_500_101));
    }

    #[test]
    fn idle_gap_resets_old_events_without_losing_the_interface() {
        let mut m = Monitor::default();
        let event = Reading {
            index: 3,
            medium: Medium::Wifi,
            drops: Some((10, 20)),
            scanning: Some(true),
        };
        m.previous = m.fresh(event, 0);
        let next = Reading {
            drops: Some((14, 21)),
            ..event
        };
        let signal = m.fresh(next, 1_000_000).signal(m.previous);
        assert!(signal.scan && signal.discards);
        let stale = m.fresh(next, 5_000_000).signal(m.previous);
        assert_eq!(
            stale,
            Signal {
                medium: Medium::Wifi,
                ..Signal::default()
            }
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn scan_start_can_advance_fresh_feedback_even_while_sampling() {
        let mut link = Monitor::new(Some(std::net::Ipv4Addr::LOCALHOST.into()), &[FEATURE_LINK]);
        let (adapter, start) = os::Adapter::simulated();
        let wifi = Reading {
            index: 3,
            medium: Medium::Wifi,
            ..Reading::default()
        };
        link.task = Some(tokio::spawn(async move { (adapter, wifi) }));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !link.task.as_ref().unwrap().is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(link.report(1).unwrap().medium, Medium::Wifi);
        // Simulate the periodic worker holding the adapter without an ACK due.
        let _worker = link.adapter.take().unwrap();
        let notified = link.scan_wake().unwrap().notified();
        start();
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .unwrap();
        assert!(!link.pending_start(200_000, None));
        assert!(!link.pending_start(200_000, Some(99_999)));
        assert!(!link.pending_start(200_000, Some(200_001)));
        assert!(!link.pending_start(2_000_000, Some(2_000_000)));
        assert!(link.pending_start(200_000, Some(100_000)));
        assert!(link.report(200_000).unwrap().scan);
        assert!(!link.pending_start(200_001, Some(200_001)));
        assert!(link.report(200_001).is_none());
        assert!(link.report(231_999).is_none());
        assert!(link.report(232_000).unwrap().scan);
        assert!(link.report(232_001).is_none());
        // If a normal report won the race, the wakeup must not repeat it.
        start();
        assert!(link.report(300_000).unwrap().scan);
        assert!(!link.pending_start(300_001, Some(300_001)));
        assert!(link.report(332_000).unwrap().scan);
        assert!(link.report(731_999).is_none());
        assert!(link.report(732_000).unwrap().scan);
        assert!(link.report(732_001).is_none());
        assert!(!link.pending_start(732_001, Some(732_001)));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn lookup_after_idle_reports_live_scan_without_replaying_old_counters() {
        let mut link = Monitor::new(Some(std::net::Ipv4Addr::LOCALHOST.into()), &[FEATURE_LINK]);
        let (adapter, start) = os::Adapter::simulated();
        let mut wifi = Reading {
            index: 3,
            medium: Medium::Wifi,
            drops: Some((1, 1)),
            ..Default::default()
        };
        link.previous = link.fresh(wifi, 1);
        wifi.drops = Some((10, 20));
        start();
        link.task = Some(tokio::spawn(async move { (adapter, wifi) }));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !link.task.as_ref().unwrap().is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let signal = link.report(2_000_000).unwrap();
        assert!(signal.scan && !signal.discards);
        assert!(!link.pending_start(2_000_001, Some(2_000_001)));
        assert!(link.report(2_000_001).is_none());
        assert!(link.report(2_032_000).unwrap().scan);
    }

    #[test]
    fn wifi_policy_requires_a_recent_identified_route() {
        let mut m = Monitor::default();
        m.previous.medium = super::super::Medium::Wifi;
        m.sampled_at = Some(10);
        assert!(!m.wifi(10));
        m.ip = Some("192.0.2.1".parse().unwrap());
        assert!(m.wifi(10));
        assert!(!m.wifi(1_500_011));
        m.previous.medium = super::super::Medium::Wired;
        assert!(!m.wifi(10));
    }

    #[tokio::test]
    async fn lookup_does_not_wait_or_send_extra_reports() {
        let ip = Some(std::net::Ipv4Addr::LOCALHOST.into());
        let mut old = Monitor::new(ip, &[]);
        assert!(old.scan_wake().is_none());
        assert!(!old.pending_start(1, Some(1)));
        assert!(old.report(0).is_none());
        assert!(old.task.is_none());
        let mut link = Monitor::new(ip, &[FEATURE_LINK]);
        assert!(!link.striped_fec);
        let stripes = crate::negotiation::FEATURE_STRIPED_FEC;
        assert!(!Monitor::new(ip, &[stripes]).striped_fec);
        assert!(Monitor::new(ip, &[FEATURE_LINK, stripes]).striped_fec);
        assert!(link.report(1).is_none());
        assert!(link.report(2).is_none());
        // Loopback is isolated. The adapter may not be visible in a sandbox.
        let mut task = link.task.take().unwrap();
        let result = (&mut task).await.unwrap();
        link.task = Some(tokio::spawn(async move { result }));
        tokio::task::yield_now().await;
        let first = link.report(25_000);
        if let Some(first) = first {
            assert_eq!(first.medium, Medium::Other);
        }
        assert!(link.report(25_001).is_none());
        link.recovered = 1;
        assert_eq!(link.report(25_002).unwrap().recovered, 1);
        assert!(link.report(25_003).is_none());
        link.task = Some(tokio::spawn(std::future::pending()));
        assert!(link.report(1_100_000).is_none() || link.previous.medium != Medium::Unknown);
        link.task.as_ref().unwrap().abort();
        tokio::task::yield_now().await;
        assert_eq!(link.sample(1_300_000), Signal::default());
        assert!(link.ip.is_none());
    }
}
