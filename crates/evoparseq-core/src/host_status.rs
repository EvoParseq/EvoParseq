//! Host UI observation, independent from media-route evidence or credentials.
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Signaling {
    Disconnected = 0,
    Connecting = 1,
    Connected = 2,
    Unavailable = 3,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    pub signaling: Signaling,
    pub session_active: bool,
}
#[derive(Default)]
pub struct HostStatus {
    signaling: AtomicU8,
    active: AtomicBool,
    pub(crate) spectator: Option<tokio::sync::watch::Receiver<bool>>,
    mapping_permission: Option<std::path::PathBuf>,
}
impl HostStatus {
    pub fn with_mapping_permission(path: std::path::PathBuf) -> Self {
        Self {
            mapping_permission: Some(path),
            ..Self::default()
        }
    }
    pub fn with_spectator(mut self, policy: tokio::sync::watch::Receiver<bool>) -> Self {
        self.spectator = Some(policy);
        self
    }
    pub fn allows_mapping(&self) -> bool {
        self.mapping_permission
            .as_ref()
            .is_some_and(|p| p.is_file())
    }
    pub fn snapshot(&self) -> Snapshot {
        let signaling = match self.signaling.load(Ordering::Acquire) {
            1 => Signaling::Connecting,
            2 => Signaling::Connected,
            3 => Signaling::Unavailable,
            _ => Signaling::Disconnected,
        };
        Snapshot {
            signaling,
            session_active: self.active.load(Ordering::Acquire),
        }
    }
    pub(crate) fn set_signaling(&self, value: Signaling) {
        self.signaling.store(value as u8, Ordering::Release);
    }
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) fn set_active(&self, value: bool) {
        self.active.store(value, Ordering::Release);
    }
}
impl Snapshot {
    pub fn label(self) -> &'static str {
        match (self.signaling, self.session_active) {
            (Signaling::Disconnected, _) => "Nostr disconnected",
            (Signaling::Connecting, _) => "Connecting to Nostr…",
            (Signaling::Unavailable, true) => "Nostr unavailable · Session active",
            (Signaling::Unavailable, false) => "Nostr unavailable · Reconnecting",
            (Signaling::Connected, true) => "Nostr connected · Session active",
            (Signaling::Connected, false) => "Nostr connected · Ready",
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signaling_and_media_lifecycle_remain_distinct() {
        let (_tx, policy) = tokio::sync::watch::channel(true);
        let status = HostStatus::default().with_spectator(policy);
        assert!(*status.spectator.as_ref().unwrap().borrow());
        assert_eq!(status.snapshot().label(), "Nostr disconnected");
        for (signal, active, label) in [
            (Signaling::Connecting, false, "Connecting to Nostr…"),
            (Signaling::Connected, false, "Nostr connected · Ready"),
            (
                Signaling::Connected,
                true,
                "Nostr connected · Session active",
            ),
            (
                Signaling::Unavailable,
                true,
                "Nostr unavailable · Session active",
            ),
            (
                Signaling::Unavailable,
                false,
                "Nostr unavailable · Reconnecting",
            ),
        ] {
            status.set_signaling(signal);
            status.set_active(active);
            let snapshot = status.snapshot();
            assert_eq!(snapshot.signaling, signal);
            assert_eq!(snapshot.session_active, active);
            assert_eq!(snapshot.label(), label);
        }
    }
}
