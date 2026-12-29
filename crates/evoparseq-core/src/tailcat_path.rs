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
use crate::control::{Panel, TailcatStatus};
const BUDGET_MS: u64 = 300;
fn cadence(previous: &str, path: &str, failures: u32) -> Duration {
    let ms = match (previous == path, path) {
        (false, _) => 250,
        (_, "direct") => 750,
        (_, "derp") => 500,
        _ if failures >= 4 => 2000,
        _ if failures >= 2 => 1000,
        _ => 500,
    };
    Duration::from_millis(ms)
}

struct Probe {
    rtt_us: Option<u64>,
    path: &'static str,
    region: Option<String>,
    region_id: Option<u64>,
    reason: &'static str,
}
impl Probe {
    fn parse(value: &serde_json::Value) -> Self {
        let path = probe_route(value);
        let region = if path == "derp" {
            value["derp_region_code"]
                .as_str()
                .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic()))
                .map(str::to_ascii_uppercase)
                .or_else(|| value["derp_region_id"].as_u64().map(|n| format!("#{n}")))
        } else {
            None
        };
        Self {
            rtt_us: value["latency"]
                .as_f64()
                .filter(|s| (0.0..=1.0).contains(s) && path != "unknown")
                .map(|s| (s * 1_000_000.0).round() as u64),
            path,
            region_id: if path == "derp" {
                value["derp_region_id"].as_u64()
            } else {
                None
            },
            region,
            reason: if path == "unknown" {
                "no_evidence"
            } else {
                "ok"
            },
        }
    }
    fn failed(reason: &'static str) -> Self {
        Self {
            path: "unknown",
            rtt_us: None,
            region: None,
            region_id: None,
            reason,
        }
    }
}
// Diagnostic only. A relay ping must never renew a route lease or block discovery.
fn relay_rtt(owner: &super::Handle) -> Option<i32> {
    let ping = owner.0.relay_ping?;
    let token = owner.0.deadline(300).ok()?;
    let mut ms = -1;
    // SAFETY: the owner and deadline stay live through the synchronous call.
    let status = unsafe { ping(owner.1, token.1, &mut ms, std::ptr::null_mut()) };
    (status == 0 && ms >= 0).then_some(ms)
}

fn sample_relay(socket: &Socket, last: &mut Option<Instant>, now: Instant) {
    if last.is_some_and(|t| now.duration_since(t) < Duration::from_secs(30))
        || !log::log_enabled!(target:crate::diagnostics::TARGET, log::Level::Info)
    {
        return;
    }
    let Some(flow) = socket.probe.as_ref() else {
        return;
    };
    let weak = Arc::downgrade(flow);
    *last = Some(now);
    tokio::task::spawn_blocking(move || {
        if let Some(ms) = weak.upgrade().and_then(|flow| relay_rtt(&flow._owner)) {
            log::info!(target:crate::diagnostics::TARGET,"tailcat_derp_rtt_ms={ms}");
        }
    });
}

fn query(flow: Arc<Flow>, limit: u64) -> Probe {
    let owner = &flow._owner;
    let api = owner.0;
    match api
        .deadline(limit as i64)
        .map_err(|_| "token_failed")
        .and_then(|token| owner.query_json(api.probe, &token))
    {
        Ok(v) => Probe::parse(&v),
        Err(reason) => Probe::failed(reason),
    }
}
#[derive(Default)]
struct History {
    last: Option<(&'static str, Instant)>,
    previous_direct: Option<Instant>,
    failures: u32,
    deadline_ms: u64,
}
impl History {
    fn deadline(&self) -> u64 {
        self.deadline_ms.clamp(BUDGET_MS, 1000)
    }
    fn record(
        &mut self,
        probe: &Probe,
        elapsed: u64,
        now: Instant,
        direct_budget: bool,
    ) -> TailcatStatus {
        let known = probe.path != "unknown";
        if known {
            self.failures = 0;
            // Keep headroom on slow links, decay gradually after transient delays.
            self.deadline_ms = (self.deadline() * 3 / 4)
                .max(elapsed.saturating_mul(2))
                .clamp(BUDGET_MS, 1000);
        } else {
            self.failures = self.failures.saturating_add(1);
            if probe.reason == "timeout" {
                self.deadline_ms = (self.deadline() * 2).min(1000);
            }
        }
        let direct = probe.path == "direct";
        let confirmed = match probe.path {
            "direct"
                if self
                    .previous_direct
                    .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(3)) =>
            {
                Some(if direct_budget {
                    "Direct"
                } else {
                    "Direct (limited)"
                })
            }
            "derp" => Some("DERP"),
            _ => None,
        };
        self.previous_direct = direct.then_some(now);
        if let Some(method) = confirmed {
            self.last = Some((method, now));
        }
        let recent = self
            .last
            .filter(|(_, t)| now.saturating_duration_since(*t) < Duration::from_secs(3));
        let (method, detail_label, detail) = match (confirmed, recent) {
            (Some(method), _) => match &probe.region {
                Some(region) => (method, "DERP region", region.clone()),
                None => match probe.rtt_us {
                    Some(us) => (method, "Path RTT", format!("{:.1} ms", us as f64 / 1000.0)),
                    None => (method, "Probe time", format!("{elapsed} ms")),
                },
            },
            (None, _) if direct => ("Checking…", "Candidate", "Direct".into()),
            (None, Some((last, _))) if self.failures < 3 => {
                ("Checking…", "Last confirmed", last.into())
            }
            _ => ("Unknown", "Missed probes", self.failures.to_string()),
        };
        TailcatStatus {
            region_id: probe.region_id,
            method,
            detail_label,
            detail,
            updated: now,
        }
    }
}
fn budget_path(probe: &Probe, elapsed: Duration) -> &'static str {
    if elapsed <= Duration::from_millis(BUDGET_MS) {
        probe.path
    } else {
        "unknown"
    }
}
// A slow discovery result may inform the overlay, never renew the rate lease.
// Use the existing sleep interval for late replies, without issuing a second ping.
pub(crate) async fn observe(
    socket: &Socket,
    conn: &dtls::conn::DTLSConn,
    panel: Option<&Panel>,
    enabled: bool,
) -> Result<()> {
    if !enabled {
        return std::future::pending().await;
    }
    let mut sequence = 0u32;
    let mut previous = "";
    let mut history = History::default();
    let mut last_log = None;
    let mut relay_sample = None;
    loop {
        let flow = socket
            .probe
            .clone()
            .ok_or_else(|| anyhow::anyhow!("missing Tailcat peer"))?;
        let limit = history.deadline();
        let start = Instant::now();
        let mut job = tokio::task::spawn_blocking(move || {
            let probe = query(flow, limit);
            (probe, start.elapsed())
        });
        let early = tokio::time::timeout(Duration::from_millis(BUDGET_MS), &mut job)
            .await
            .ok();
        let path = early
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map_or("unknown", |(p, ms)| budget_path(p, *ms));
        let direct = path == "direct" && previous == "direct";
        socket.lease.update(direct);
        let state = match path {
            "direct" if direct => 2,
            "derp" => 1,
            _ => 0,
        };
        crate::services::send(conn, Channel::Feedback, sequence, &[b'T', b'C', 1, state]).await?;
        let sent = tokio::time::Instant::now();
        let result = match early {
            Some(result) => result,
            None => job.await,
        };
        let (probe, elapsed) =
            result.unwrap_or_else(|_| (Probe::failed("worker_failed"), start.elapsed()));
        let ms = elapsed.as_millis() as u64;
        let status = history.record(&probe, ms, start + elapsed, direct);
        if probe.path == "derp" && previous == "derp" {
            sample_relay(socket, &mut relay_sample, Instant::now());
        }
        let interval = cadence(previous, path, history.failures);
        let key = (
            probe.path,
            probe.region.clone(),
            probe.reason,
            status.method,
            direct,
        );
        if last_log.as_ref() != Some(&key) || sequence.is_multiple_of(10) {
            let region = probe.region.as_deref().unwrap_or("-");
            let rtt = probe
                .rtt_us
                .map_or_else(|| "unknown".to_owned(), |us| us.to_string());
            let interval_ms = interval.as_millis();
            log::info!(target:crate::diagnostics::TARGET,
                "tailcat_probe_route={} direct_budget={direct} method={} region={region} probe_ms={ms} discovery_rtt_us={rtt} interval_ms={interval_ms} timeout_ms={limit} reason={} misses={} last_confirmed={}",
                probe.path, status.method, probe.reason, history.failures, history.last.map_or("none", |v| v.0));
            last_log = Some(key);
        }
        if let Some(p) = panel {
            *p.tailcat.lock().unwrap() = Some(status);
        }
        previous = path;
        sequence = sequence.wrapping_add(1);
        tokio::time::sleep_until(sent + interval).await;
    }
}

#[cfg(any(feature = "host-capture", test))]
pub(crate) struct Policy {
    lease: Arc<Lease>,
    requested: u32,
    last: Option<u32>,
    enabled: bool,
}
#[cfg(any(feature = "host-capture", test))]
impl Policy {
    pub fn new(socket: &Socket, requested: u32, enabled: bool) -> Self {
        Self {
            lease: socket.lease.clone(),
            requested,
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
    pub fn request(&mut self, rate: u32) {
        self.requested = rate;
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
    fn relay_ping_handles_zero_and_missing_evidence() {
        use super::super::{tests::MOCK, Api, ErrOut, Handle};
        unsafe extern "C" fn ping(id: u64, token: u64, out: *mut i32, _: ErrOut) -> i32 {
            if token != 7 || id == 3 {
                return 3;
            }
            // SAFETY: the fixture is called with an exclusive output pointer.
            unsafe {
                *out = id as i32 - 1;
            }
            0
        }
        static API: Api = Api {
            relay_ping: Some(ping),
            ..MOCK
        };
        assert_eq!(relay_rtt(&Handle(&MOCK, 1)), None);
        for (id, expected) in [(0, None), (1, Some(0)), (2, Some(1)), (3, None)] {
            assert_eq!(relay_rtt(&Handle(&API, id)), expected);
        }
    }
    #[test]
    fn cadence_recovers_immediately_on_path_change() {
        for (prev, path, misses, ms) in [
            ("", "derp", 0, 250),
            ("direct", "derp", 0, 250),
            ("derp", "derp", 0, 500),
            ("derp", "direct", 0, 250),
            ("direct", "direct", 0, 750),
            ("unknown", "unknown", 1, 500),
            ("unknown", "unknown", 2, 1000),
            ("unknown", "unknown", 10, 2000),
            ("unknown", "direct", 0, 250),
        ] {
            assert_eq!(cadence(prev, path, misses), Duration::from_millis(ms));
        }
    }
    #[test]
    fn native_latency_is_distinct_from_probe_wall_time() {
        let mut h = History::default();
        for latency in [-1.0, 1.1] {
            assert_eq!(
                Probe::parse(&serde_json::json!({"endpoint":"test","latency":latency})).rtt_us,
                None
            );
        }
        let p = Probe::parse(&serde_json::json!({"endpoint":"test","latency":0.012345}));
        assert_eq!(p.rtt_us, Some(12345));
        let now = Instant::now();
        h.record(&p, 30, now, false);
        let s = h.record(&p, 30, now, true);
        assert_eq!((s.detail_label, s.detail.as_str()), ("Path RTT", "12.3 ms"));
        assert_eq!(budget_path(&p, Duration::from_millis(301)), "unknown");
    }
    #[test]
    fn evidence_is_bounded_and_late_diagnostics_cannot_unlock_direct() {
        use serde_json::json;
        let mut h = History::default();
        let now = Instant::now();
        let derp = Probe::parse(&json!({"derp_region_id":5,"derp_region_code":"fra"}));
        let direct = Probe::parse(&json!({"endpoint":"private","derp_region_id":5}));
        let error = Probe::failed("timeout");
        assert_eq!(h.deadline(), 300);
        assert_eq!(h.record(&direct, 10, now, false).method, "Checking…");
        assert_eq!(h.record(&direct, 10, now, true).method, "Direct");
        let s = h.record(&derp, 100, now, false);
        assert_eq!((s.method, s.detail.as_str()), ("DERP", "FRA"));
        let s = h.record(&error, 300, now, false);
        assert_eq!((s.method, s.detail.as_str()), ("Checking…", "DERP"));
        assert_eq!(h.deadline(), 600);
        assert_eq!(h.record(&error, 600, now, false).method, "Checking…");
        assert_eq!(h.deadline(), 1000);
        assert_eq!(h.record(&error, 1000, now, false).method, "Unknown");
        assert_eq!(h.record(&direct, 400, now, false).method, "Checking…");
        assert_eq!(
            h.record(&direct, 420, now, false).method,
            "Direct (limited)"
        );
        assert_eq!(h.deadline(), 840);
        assert_eq!(budget_path(&direct, Duration::from_millis(300)), "direct");
        assert_eq!(budget_path(&direct, Duration::from_millis(301)), "unknown");
        assert_eq!(
            h.record(&error, 300, now + Duration::from_secs(3), false)
                .method,
            "Unknown"
        );
        assert_eq!(
            h.record(&direct, 1, now + Duration::from_secs(4), false)
                .method,
            "Checking…"
        );
        assert_eq!(
            Probe::parse(&json!({"derp_region_id":5,"derp_region_code":"bad\nvalue"}))
                .region
                .as_deref(),
            Some("#5")
        );
        assert_eq!(Probe::parse(&json!({})).reason, "no_evidence");
        assert!(direct.region.is_none());
        assert_eq!(
            h.record(&direct, 10, now + Duration::from_secs(8), true)
                .method,
            "Checking…"
        );
    }
    #[test]
    fn only_fresh_negotiated_reports_can_raise_the_ceiling() {
        let mut p = Policy {
            requested: 50_000_000,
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
        assert_eq!(p.cap(), 50_000_000);
        p.request(super::super::VIDEO_CAP);
        assert_eq!(p.cap(), super::super::VIDEO_CAP);
        p.request(20_000_000);
        assert_eq!(p.cap(), 20_000_000);
        assert!(p.report(3, b"TC\x01\x01"));
        assert!(p.report(2, direct));
        assert_eq!(p.cap(), super::super::VIDEO_CAP);
        assert!(p.report(4, direct));
        p.lease.until.store(0, Ordering::Release);
        assert_eq!(p.cap(), super::super::VIDEO_CAP);
        p.request(1_000_000);
        assert!(p.report(5, b"TC\x01\x00"));
        assert_eq!(p.cap(), 1_000_000);
    }
}
