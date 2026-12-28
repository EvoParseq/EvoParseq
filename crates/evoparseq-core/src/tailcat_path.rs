use super::{probe_route, Flow, Socket};
use crate::protocol::Channel;
use anyhow::Result;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

pub(crate) const FEATURE: u16 = 13;
pub(crate) fn hello() -> crate::negotiation::Hello {
    let mut hello = crate::negotiation::Hello::implemented();
    hello.features.push(crate::negotiation::Feature {
        id: FEATURE,
        required: false,
    });
    hello
}

#[derive(Default)]
pub(super) struct Lease {
    epoch: std::sync::OnceLock<Instant>,
    until: AtomicU64,
}
impl Lease {
    fn now(&self) -> u64 {
        self.epoch.get_or_init(Instant::now).elapsed().as_millis() as u64
    }
    fn update(&self, direct: bool) {
        self.until.store(
            if direct { self.now() + 1600 } else { 0 },
            Ordering::Release,
        )
    }
    pub(super) fn direct(&self) -> bool {
        self.now() < self.until.load(Ordering::Acquire)
    }
}
fn query(flow: Arc<Flow>) -> &'static str {
    let owner = &flow._owner;
    let api = owner.0;
    let probe = api
        .deadline(300)
        .and_then(|token| owner.json(api.probe, &token));
    probe.as_ref().map_or("unknown", probe_route)
}
// Piggyback on authenticated session lifetime, never block the media reader.
pub(crate) async fn observe(
    socket: &Socket,
    conn: &dtls::conn::DTLSConn,
    enabled: bool,
) -> Result<()> {
    if !enabled {
        return std::future::pending().await;
    }
    let mut sequence = 0u32;
    let mut previous = "";
    loop {
        let flow = socket
            .probe
            .clone()
            .ok_or_else(|| anyhow::anyhow!("missing Tailcat peer"))?;
        let path = tokio::task::spawn_blocking(move || query(flow))
            .await
            .unwrap_or("unknown");
        let direct = path == "direct" && previous == "direct";
        socket.lease.update(direct);
        if path != previous || sequence.is_multiple_of(10) {
            log::info!(target:crate::diagnostics::TARGET,"tailcat_probe_route={path} direct_budget={direct}");
        }
        let state = match path {
            "direct" if direct => 2,
            "derp" => 1,
            _ => 0,
        };
        crate::services::send(conn, Channel::Feedback, sequence, &[b'T', b'C', 1, state]).await?;
        previous = path;
        sequence = sequence.wrapping_add(1);
        tokio::time::sleep(Duration::from_millis(750)).await;
    }
}

#[cfg(any(feature = "host-capture", test))]
pub(crate) struct Policy {
    lease: Arc<Lease>,
    requested: u32,
    applied: u32,
    last: Option<u32>,
    enabled: bool,
}
#[cfg(any(feature = "host-capture", test))]
impl Policy {
    pub fn new(socket: &Socket, requested: u32, enabled: bool) -> Self {
        Self {
            lease: socket.lease.clone(),
            requested,
            applied: requested.min(super::VIDEO_CAP),
            last: None,
            enabled,
        }
    }
    pub fn report(&mut self, seq: u32, bytes: &[u8]) -> bool {
        let [b'T', b'C', 1, path @ 0..=2] = bytes else {
            return false;
        };
        if !self.enabled {
            return false;
        }
        if self.last.is_none_or(|old| crate::protocol::newer(seq, old)) {
            self.last = Some(seq);
            self.lease.update(*path == 2);
        }
        true
    }
    // Each encoded unit repeats the worker's initial, capped configuration.
    // Only a changed control value replaces the user's requested ceiling.
    pub fn configured(&mut self, rate: u32) -> u32 {
        if self.applied != rate {
            self.applied = rate;
            self.requested = rate;
        }
        self.cap()
    }
    pub fn cap(&self) -> u32 {
        if self.lease.direct() {
            self.requested
        } else {
            self.requested.min(super::VIDEO_CAP)
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_fresh_negotiated_reports_can_raise_the_ceiling() {
        let mut p = Policy {
            requested: 50_000_000,
            applied: super::super::VIDEO_CAP,
            lease: Arc::default(),
            last: None,
            enabled: false,
        };
        let direct = b"TC\x01\x02";
        assert!(!p.report(1, direct));
        assert_eq!(p.cap(), super::super::VIDEO_CAP);
        p.enabled = true;
        assert!(!p.report(1, b"bad"));
        assert!(p.report(2, direct));
        assert_eq!(p.configured(super::super::VIDEO_CAP), 50_000_000);
        assert_eq!(p.configured(super::super::VIDEO_CAP), 50_000_000);
        assert_eq!(p.configured(20_000_000), 20_000_000);
        assert!(p.report(3, b"TC\x01\x01"));
        assert!(p.report(2, direct));
        assert_eq!(p.cap(), super::super::VIDEO_CAP);
        assert!(p.report(4, direct));
        p.lease.until.store(0, Ordering::Release);
        assert_eq!(p.cap(), super::super::VIDEO_CAP);
        assert_eq!(p.configured(1_000_000), 1_000_000);
        assert!(p.report(5, b"TC\x01\x00"));
        assert_eq!(p.cap(), 1_000_000);
    }
}
