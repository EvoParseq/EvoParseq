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

// One outstanding lookup at most. Use existing ACK traffic to sample, with
// no new media wakeups, no synchronous OS calls and no work while idle.
#[derive(Default)]
pub(crate) struct Monitor {
    ip: Option<IpAddr>,
    pub negotiated: bool,
    pub striped_fec: bool,
    next: u64,
    task: Option<JoinHandle<(os::Adapter, Reading)>>,
    adapter: Option<os::Adapter>,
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

    pub fn sample(&mut self, now: u64) -> Signal {
        let mut signal = Signal {
            medium: self.previous.medium,
            ..Signal::default()
        };
        if now < self.next {
            // Drain stale notifications too, before checking their age.
            if self.adapter.as_ref().is_some_and(os::Adapter::take_scan)
                && self.recent(now)
                && signal.medium == super::Medium::Wifi
            {
                signal.scan = true;
                log::info!(target:crate::diagnostics::TARGET,"link_sample medium=Wifi scan_event=true");
            }
            return signal;
        }
        let Some(ip) = self.ip else {
            return signal;
        };
        if let Some(mut pending) = self.task.take() {
            match (&mut pending).now_or_never() {
                Some(Ok((adapter, reading))) => {
                    // After an idle interval there is no evidence that a
                    // queued notification or a counter delta is recent.
                    let reading = self.fresh(reading, now);
                    signal = reading.signal(self.previous);
                    self.previous = reading;
                    self.adapter = Some(adapter);
                    self.next = now.saturating_add(980_000);
                    return signal;
                }
                Some(Err(_)) => {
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
        self.next = now.saturating_add(20_000);
        self.task = Some(tokio::task::spawn_blocking(move || {
            let mut adapter = adapter;
            let reading = adapter.read(ip).unwrap_or_else(|| {
                adapter = os::Adapter::default();
                Reading::default()
            });
            (adapter, reading)
        }));
        signal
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

    #[tokio::test]
    async fn lookup_does_not_wait_or_send_extra_reports() {
        let ip = Some(std::net::Ipv4Addr::LOCALHOST.into());
        let mut old = Monitor::new(ip, &[]);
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
