//! Private host liveness. A fresh lease is not proof of a usable media route.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub const HEARTBEAT: Duration = Duration::from_secs(20);
pub const TTL: u64 = 60;
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Online,
    Busy,
    Offline,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    pub host_instance: String,
    pub status: State,
    pub timestamp: u64,
    pub expires: u64,
    pub sequence: u64,
}
impl Lease {
    pub fn validate(&self, now: u64) -> Result<()> {
        crate::signaling::validate_instance(&self.host_instance)?;
        ensure!(self.sequence > 0, "invalid presence sequence");
        ensure!(
            self.timestamp <= now.saturating_add(5),
            "future presence timestamp"
        );
        ensure!(
            self.timestamp.checked_add(TTL) == Some(self.expires) && self.expires > now,
            "expired or invalid presence lease"
        );
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Status {
    #[default]
    Unknown,
    Online,
    Busy,
    Offline,
}
impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Online => "Online",
            Self::Busy => "Busy",
            Self::Offline => "Offline",
        }
    }
    pub fn detail(self) -> &'static str {
        match self {
            Self::Unknown => "No fresh authenticated heartbeat",
            Self::Online => "Ready to connect",
            Self::Busy => "Host session active",
            Self::Offline => "Host reported shutdown",
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub key: String,
    pub status: Status,
    pub last_seen: Option<u64>,
}
#[derive(Default)]
pub(crate) struct Tracker {
    latest: Option<(Lease, Instant)>,
    retired: VecDeque<String>,
}
impl Tracker {
    pub(crate) fn accept(
        &mut self,
        lease: Lease,
        now: u64,
        monotonic: Instant,
        solicited: bool,
    ) -> bool {
        if lease.validate(now).is_err() {
            return false;
        }
        if let Some((old, _)) = &self.latest {
            if old.host_instance == lease.host_instance {
                if lease.sequence <= old.sequence || lease.timestamp < old.timestamp {
                    return false;
                }
            } else {
                if self.retired.contains(&lease.host_instance)
                    || lease.timestamp < old.timestamp
                    || (lease.timestamp == old.timestamp && !solicited)
                {
                    return false;
                }
                self.retired.push_back(old.host_instance.clone());
                if self.retired.len() > 8 {
                    self.retired.pop_front();
                }
            }
        }
        let remaining = lease.expires.saturating_sub(now).min(TTL);
        self.latest = Some((lease, monotonic + Duration::from_secs(remaining)));
        true
    }
    pub(crate) fn view(
        &self,
        key: String,
        relay_healthy: bool,
        now: u64,
        monotonic: Instant,
    ) -> Entry {
        let status = self
            .latest
            .as_ref()
            .filter(|(lease, deadline)| {
                relay_healthy && monotonic < *deadline && now < lease.expires
            })
            .map_or(Status::Unknown, |(lease, _)| match lease.status {
                State::Online => Status::Online,
                State::Busy => Status::Busy,
                State::Offline => Status::Offline,
            });
        Entry {
            key,
            status,
            last_seen: self.latest.as_ref().map(|(lease, _)| lease.timestamp),
        }
    }
}
pub(crate) struct Publisher {
    instance: String,
    state: State,
    sequence: u64,
    pub(crate) due: Instant,
    last_query: Option<Instant>,
}
impl Publisher {
    #[cfg(test)]
    pub(crate) fn sequence_for_test(&self) -> u64 {
        self.sequence
    }
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) fn new(instance: String) -> Self {
        Self {
            instance,
            state: State::Online,
            sequence: 0,
            due: Instant::now(),
            last_query: None,
        }
    }
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) fn set(&mut self, state: State) {
        self.state = state;
        self.due = Instant::now();
    }
    pub(crate) fn issue(&mut self, now: u64, monotonic: Instant, query: bool) -> Option<Lease> {
        if query
            && self.last_query.is_some_and(|last| {
                monotonic.saturating_duration_since(last) < Duration::from_secs(1)
            })
        {
            return None;
        }
        self.sequence = self.sequence.checked_add(1)?;
        self.due = monotonic + HEARTBEAT;
        if query {
            self.last_query = Some(monotonic);
        }
        Some(Lease {
            host_instance: self.instance.clone(),
            status: self.state,
            timestamp: now,
            expires: now.checked_add(TTL)?,
            sequence: self.sequence,
        })
    }
}

/// One cancellable async monitor; sockets are shared across paired hosts.
/// No media/ICE resources, relay-list advertisements, disk cache or OS thread.
pub async fn monitor(
    identity: crate::secure::Identity,
    peers: Vec<crate::secure::Peer>,
    emit: impl FnMut(Vec<Entry>) -> bool,
) -> Result<()> {
    crate::signaling::automatic::presence_network::monitor(identity, peers, emit).await
}

#[cfg(test)]
mod tests {
    use super::*;
    fn lease(state: State, sequence: u64, timestamp: u64) -> Lease {
        Lease {
            host_instance: "a".repeat(32),
            status: state,
            sequence,
            timestamp,
            expires: timestamp + TTL,
        }
    }
    #[test]
    fn replay_reordering_restart_and_monotonic_expiry_never_rejuvenate_old_state() {
        let mut tracker = Tracker::default();
        let start = Instant::now();
        assert_eq!(
            tracker.view("key".into(), true, 100, start).status,
            Status::Unknown
        );
        assert!(tracker.accept(lease(State::Online, 1, 100), 100, start, false));
        assert_eq!(
            tracker.view("key".into(), true, 100, start).status,
            Status::Online
        );
        assert!(!tracker.accept(lease(State::Offline, 1, 100), 101, start, false));
        assert!(tracker.accept(lease(State::Busy, 2, 101), 101, start, false));
        assert_eq!(
            tracker.view("key".into(), true, 101, start).status,
            Status::Busy
        );
        assert!(!tracker.accept(lease(State::Online, 3, 100), 101, start, false));
        let mut next = lease(State::Online, 1, 101);
        next.host_instance = "b".repeat(32);
        assert!(!tracker.accept(next.clone(), 101, start, false));
        assert!(tracker.accept(next, 101, start, true));
        assert!(!tracker.accept(lease(State::Busy, 99, 102), 102, start, true));
        assert_eq!(
            tracker.view("key".into(), false, 102, start).status,
            Status::Unknown
        );
        assert_eq!(
            tracker
                .view("key".into(), true, 102, start + Duration::from_secs(TTL))
                .status,
            Status::Unknown
        );
        assert_eq!(
            tracker.view("key".into(), true, 161, start).status,
            Status::Unknown
        );
        let mut offline = lease(State::Offline, 2, 103);
        offline.host_instance = "b".repeat(32);
        assert!(tracker.accept(offline, 103, start, false));
        assert_eq!(
            tracker.view("key".into(), true, 103, start).status,
            Status::Offline
        );
        assert_eq!(
            tracker.view("key".into(), true, 103, start).last_seen,
            Some(103)
        );
    }
    #[test]
    fn leases_enforce_bounds_and_delayed_delivery_keeps_original_deadline() {
        let start = Instant::now();
        let mut tracker = Tracker::default();
        for mutate in [0, 1, 2, 3, 4, 5] {
            let mut l = lease(State::Online, 1, 100);
            match mutate {
                0 => l.host_instance = "bad".into(),
                1 => l.sequence = 0,
                2 => l.timestamp = 106,
                3 => l.expires = 100,
                4 => l.expires += 1,
                _ => l.timestamp = u64::MAX,
            };
            assert!(l.validate(100).is_err());
            assert!(!tracker.accept(l, 100, start, false));
        }
        assert!(tracker.accept(lease(State::Online, 1, 100), 159, start, false));
        assert_eq!(
            tracker
                .view("k".into(), true, 100, start + Duration::from_secs(1))
                .status,
            Status::Unknown
        );
        assert!(!tracker.accept(lease(State::Online, 2, 100), 160, start, false));
        assert_eq!(
            serde_json::from_str::<State>("\"online\"").unwrap(),
            State::Online
        );
        assert!(serde_json::from_str::<State>("\"ready\"").is_err());
        for s in [
            Status::Unknown,
            Status::Online,
            Status::Busy,
            Status::Offline,
        ] {
            assert!(!s.label().is_empty());
            assert!(!s.detail().is_empty());
        }
    }
    #[test]
    fn publisher_transitions_are_immediate_queries_bounded_and_sequence_never_wraps() {
        let mut p = Publisher::new("a".repeat(32));
        let now = Instant::now();
        let first = p.issue(100, now, false).unwrap();
        assert_eq!(first.status, State::Online);
        assert_eq!(p.due, now + HEARTBEAT);
        p.set(State::Busy);
        let busy = p.issue(101, now, true).unwrap();
        assert_eq!(busy.sequence, 2);
        assert_eq!(busy.status, State::Busy);
        assert!(p.issue(101, now, true).is_none());
        assert!(p.issue(102, now + Duration::from_secs(1), true).is_some());
        p.set(State::Offline);
        assert_eq!(p.issue(102, now, false).unwrap().status, State::Offline);
        p.sequence = u64::MAX;
        assert!(p.issue(102, now, false).is_none());
    }
}
