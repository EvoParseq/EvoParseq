//! Optional timing on the encrypted cumulative Nostr candidate stream.
//! Offer and answer are the two readiness signals. No wall clocks are shared.
use sha2::{Digest, Sha256};
use std::sync::Mutex;
use tokio::time::{Duration, Instant};
use webrtc_ice::agent::ProbeSchedule;

const RETRY: Duration = Duration::from_millis(450);
const MAX_AGE: Duration = Duration::from_millis(1200);
const TTL: Duration = Duration::from_secs(600);
const OFFER: &str = " epq-window 1";
const READY: &str = " epq-ready ";

#[derive(Clone, Default)]
pub(super) struct Window {
    tag: String,
    sent: Option<Instant>,
    scope: Option<[u8; 32]>,
}
impl Window {
    pub(super) fn decorate(&self, candidates: &mut [String]) {
        if let Some(first) = candidates.first_mut().filter(|first| {
            !self.tag.is_empty()
                && first.len() + self.tag.len() <= 1024
                && first.split_whitespace().nth(7) == Some("host")
        }) {
            first.push_str(&self.tag);
        }
    }

    pub(super) fn prepare(
        &mut self,
        local: &mut [String],
        answer_to: Option<(&[String], Instant)>,
        now: Instant,
    ) {
        *self = Self::default();
        self.tag = match answer_to {
            None => OFFER.into(),
            Some((offer, received)) if offer.first().is_some_and(|s| s.ends_with(OFFER)) => {
                format!("{READY}{}", now.duration_since(received).as_millis())
            }
            _ => return,
        };
        self.decorate(local);
        if local.first().is_some_and(|s| s.ends_with(&self.tag)) {
            self.sent = Some(now);
        }
    }

    pub(super) fn schedule(
        &mut self,
        local: &[String],
        remote: &[String],
        peer: &[u8],
        now: Instant,
    ) -> ProbeSchedule {
        self.scope = None;
        let Some(sent) = self.sent else {
            return ProbeSchedule::default();
        };
        let elapsed = now.duration_since(sent);
        let half = if self.tag == OFFER {
            let Some(processing) = remote
                .first()
                .and_then(|s| s.rsplit_once(READY))
                .and_then(|(_, v)| v.parse::<u64>().ok())
                .map(Duration::from_millis)
                .and_then(|delay| elapsed.checked_sub(delay))
            else {
                return ProbeSchedule::default();
            };
            log::info!(target:crate::diagnostics::TARGET,"nat_signaling offer_answer_ms={} estimated_rtt_ms={} estimated_one_way_ms={}", elapsed.as_millis(),processing.as_millis(),processing.as_millis()/2);
            processing / 2
        } else {
            Duration::ZERO
        };
        // Addresses are scoped in memory only. Do not retain ICE secrets,
        // ephemeral ports or raw identifiers across attempts.
        let mut hash = Sha256::new();
        hash.update(peer);
        for list in [local, remote] {
            let Some(ip) = list.first().and_then(|c| c.split_whitespace().nth(4)) else {
                return ProbeSchedule::default();
            };
            hash.update([0]);
            hash.update(ip.as_bytes());
        }
        let key = hash.finalize().into();
        self.scope = Some(key);
        let preferred = HISTORY.lock().ok().and_then(|h| h.get(key, now));
        let expires = sent + MAX_AGE;
        let retry = RETRY
            .checked_sub(half)
            .map(|d| if self.tag == OFFER { now + d } else { sent + d })
            .filter(|at| *at > now && *at < expires);
        log::info!(target:crate::diagnostics::TARGET,"nat_window=negotiated role={} retry={} learned={} retry_in_ms={:?} remaining_ms={} preferred_rank={:?} preferred_auxiliary={:?}",if self.tag==OFFER {"host"} else {"client"},retry.is_some(),preferred.is_some(),retry.map(|at|at.duration_since(now).as_millis()),expires.saturating_duration_since(now).as_millis(),preferred.map(|(_,rank)|rank),preferred.map(|(aux,_)|aux));
        ProbeSchedule {
            retry,
            expires: Some(expires),
            preferred,
        }
    }
    pub(super) fn remember(&self, measured: bool, rank: u8, anchor: bool) {
        if let Some(key) = self.scope {
            if !anchor && rank == 0 {
                return;
            }
            if let Ok(mut h) = HISTORY.lock() {
                h.put(key, (measured, rank), Instant::now());
            }
        }
    }
}

#[cfg(test)]
#[path = "nat_matrix.rs"]
mod tests;

type Key = [u8; 32];
type Lane = (bool, u8);
struct History(Vec<(Key, Lane, Instant)>);
static HISTORY: Mutex<History> = Mutex::new(History(Vec::new()));
impl History {
    fn get(&self, key: Key, now: Instant) -> Option<Lane> {
        self.0
            .iter()
            .find(|(k, _, at)| *k == key && now.duration_since(*at) < TTL)
            .map(|e| e.1)
    }
    fn put(&mut self, key: Key, lane: Lane, now: Instant) {
        self.0
            .retain(|(k, _, at)| *k != key && now.duration_since(*at) < TTL);
        if self.0.len() == 32 {
            self.0.remove(0);
        }
        self.0.push((key, lane, now));
    }
}
