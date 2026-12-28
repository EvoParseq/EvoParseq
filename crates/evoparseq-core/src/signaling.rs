//! Nostr is an untrusted mailbox, never an authorization service or media relay.
use crate::{config::Stream, negotiation::Hello};
use anyhow::{bail, ensure, Context, Result};
use futures_util::{
    stream::{BoxStream, SelectAll, SplitSink},
    SinkExt, StreamExt,
};
use nostr::{
    nips::nip59::{GiftWrapBuilder, UnwrappedGift},
    prelude::*,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    connect_async_tls_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    Connector, MaybeTlsStream, WebSocketStream,
};

#[path = "auto_relays.rs"]
pub(crate) mod automatic;
pub(crate) use automatic::Inbox;

pub const SIGNAL_KIND: u16 = 21_731; // Application-specific inner rumor; not a registered NIP.
pub const MAX_SIGNAL: usize = 48 * 1024;
pub fn unix_seconds() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}
pub fn session_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("session RNG: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Description {
    // Present only in the authenticated Tailcat exchange. The client
    // acknowledges with an empty value. Never log the server capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tailcat: Option<String>,
    #[serde(default)]
    pub gpus: Option<Vec<crate::connection_settings::GpuPreference>>,
    pub ufrag: String,
    pub password: String,
    pub candidates: Vec<String>,
    pub fingerprint: Vec<u8>,
    pub hello: Vec<u8>,
}
impl Description {
    pub fn validate(&self) -> Result<()> {
        if let Some(gpus) = &self.gpus {
            ensure!(gpus.len() <= 64, "too many host GPUs");
            for gpu in gpus {
                Stream {
                    encoder: Some(gpu.clone()),
                    ..Default::default()
                }
                .validate()?;
            }
        }
        if let Some(address) = &self.tailcat {
            ensure!(
                self.ufrag.is_empty()
                    && self.password.is_empty()
                    && self.candidates.is_empty()
                    && address.len() <= 4096
                    && address.bytes().all(|b| b.is_ascii_graphic()),
                "invalid Tailcat description"
            );
        } else {
            ensure!(
                (4..=256).contains(&self.ufrag.len()) && (22..=256).contains(&self.password.len()),
                "invalid ICE credentials"
            );
            ensure!(
                !self.candidates.is_empty()
                    && self.candidates.len() <= 32
                    && self
                        .candidates
                        .iter()
                        .all(|c| !c.is_empty() && c.len() <= 1024),
                "invalid ICE candidates"
            );
        }
        ensure!(
            self.fingerprint.len() == 32,
            "invalid certificate fingerprint"
        );
        Hello::decode(&self.hello)?;
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Body {
    Connect {
        host_instance: String,
        route: u8,
        stream: Stream,
    },
    Offer {
        description: Description,
    },
    Answer {
        description: Description,
    },
    Reject,
    Unavailable,
    Candidates {
        snapshot: crate::candidate_exchange::Snapshot,
    },
    Discover,
    PresenceQuery,
    Presence {
        lease: crate::presence::Lease,
    },
    Challenge {
        host_instance: String,
    },
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signal {
    #[serde(skip)]
    pub(crate) authenticated_peer: Option<crate::secure::Peer>,
    pub protocol: String,
    pub version: u8,
    pub session: String,
    pub expires: u64,
    pub body: Body,
    /// Signed NIP-65 reply paths inside the encrypted connection envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reply_inbox: Option<Box<Event>>,
}
impl Signal {
    pub fn new(session: String, body: Body) -> Result<Self> {
        Ok(Self {
            authenticated_peer: None,
            reply_inbox: None,
            protocol: "evoparseq".into(),
            version: 5,
            session,
            expires: unix_seconds()?.saturating_add(60),
            body,
        })
    }
    pub fn validate(&self, now: u64) -> Result<()> {
        ensure!(
            self.protocol == "evoparseq" && self.version == 5,
            "foreign signaling protocol"
        );
        ensure!(
            self.session.len() == 32 && self.session.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid session id"
        );
        ensure!(
            self.expires > now && self.expires <= now.saturating_add(90),
            "expired or future signaling"
        );
        match &self.body {
            Body::Connect {
                host_instance,
                route,
                stream,
            } => {
                validate_instance(host_instance)?;
                ensure!(*route <= crate::route::TAILCAT_ID, "unknown route");
                stream.validate()?;
            }
            Body::Offer { description } => {
                ensure!(
                    description.tailcat.as_ref().is_none_or(|a| !a.is_empty()),
                    "missing Tailcat address"
                );
                description.validate()?;
            }
            Body::Answer { description } => {
                ensure!(
                    description.tailcat.as_ref().is_none_or(String::is_empty),
                    "unexpected Tailcat address"
                );
                description.validate()?;
            }
            Body::Reject | Body::Unavailable => {}
            Body::Candidates { snapshot } => snapshot.validate()?,
            Body::Discover | Body::PresenceQuery => {}
            Body::Presence { lease } => {
                lease.validate(now)?;
                ensure!(
                    self.expires == lease.expires,
                    "presence envelope expiry mismatch"
                );
            }
            Body::Challenge { host_instance } => validate_instance(host_instance)?,
        }
        Ok(())
    }
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) fn targets_host(&self, instance: &str) -> bool {
        matches!(&self.body,Body::Connect{host_instance,..} if host_instance==instance)
    }
    fn replay_key(&self) -> String {
        let kind = match self.body {
            Body::Connect {
                ref host_instance, ..
            } => return format!("{}:0:{host_instance}", self.session),
            Body::Offer { .. } => 1,
            Body::Answer { .. } => 2,
            Body::Reject => 3,
            Body::Unavailable => 4,
            Body::Candidates { ref snapshot } => {
                return format!(
                    "{}:5:{}:{}",
                    self.session,
                    snapshot.candidates.len(),
                    snapshot.complete
                )
            }
            Body::PresenceQuery => 8,
            Body::Presence { ref lease } => {
                return format!(
                    "{}:9:{}:{}",
                    self.session, lease.host_instance, lease.sequence
                )
            }
            Body::Discover => 6,
            Body::Challenge { .. } => 7,
        };
        format!("{}:{kind}", self.session)
    }
}
pub(crate) fn validate_instance(instance: &str) -> Result<()> {
    ensure!(
        instance.len() == 32 && instance.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid host instance"
    );
    Ok(())
}
pub fn seal(keys: &Keys, peer: PublicKey, signal: &Signal) -> Result<Event> {
    signal.validate(unix_seconds()?)?;
    let content = serde_json::to_string(signal)?;
    ensure!(content.len() < 16 * 1024, "signal payload too large");
    seal_content(keys, peer, content)
}
fn seal_content(keys: &Keys, peer: PublicKey, content: String) -> Result<Event> {
    let rumor =
        EventBuilder::new(Kind::Custom(SIGNAL_KIND), content).finalize_unsigned(keys.public_key());
    // Outer timestamps are randomized by NIP-59. Actual freshness is checked
    // against the encrypted application's expires value, not created_at.
    Ok(GiftWrapBuilder::new(peer, rumor)
        .expiration(Duration::from_secs(172_890))
        .finalize(keys)?)
}
pub fn unseal(keys: &Keys, peer: PublicKey, event: &Event, now: u64) -> Result<Signal> {
    ensure!(event.as_json().len() <= MAX_SIGNAL, "oversized Nostr event");
    let gift = UnwrappedGift::from_gift_wrap(keys, event)?;
    ensure!(
        gift.sender == peer
            && gift.rumor.pubkey == peer
            && gift.rumor.kind == Kind::Custom(SIGNAL_KIND),
        "unpaired sender or foreign event kind"
    );
    let signal: Signal = serde_json::from_str(&gift.rumor.content)?;
    signal.validate(now)?;
    Ok(signal)
}

fn protected_seal(
    identity: &crate::secure::Identity,
    peer: &crate::secure::Peer,
    signal: &Signal,
) -> Result<Event> {
    signal.validate(unix_seconds()?)?;
    let plain = zeroize::Zeroizing::new(serde_json::to_string(signal)?);
    ensure!(plain.len() < 16 * 1024, "signal payload too large");
    seal_content(
        &identity.keys,
        peer.nostr,
        identity.seal(peer, plain.as_bytes())?,
    )
}
fn protected_unseal(
    identity: &crate::secure::Identity,
    peer: &crate::secure::Peer,
    gift: UnwrappedGift,
    now: u64,
) -> Result<Signal> {
    ensure!(
        gift.sender == peer.nostr
            && gift.rumor.pubkey == peer.nostr
            && gift.rumor.kind == Kind::Custom(SIGNAL_KIND),
        "unpaired sender or foreign event kind"
    );
    let plain = identity.open(peer, &gift.rumor.content)?;
    let signal: Signal = serde_json::from_slice(&plain)?;
    signal.validate(now)?;
    Ok(signal)
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
enum Received {
    Signal(Box<Signal>),
    Acknowledged(bool, bool),
    RelayControl(usize, Vec<serde_json::Value>),
}
const PEER_LIST_SUBSCRIPTION: &str = "evoparseq-peer";
// Count rejected envelopes without logging their contents or producing a
// synchronous log entry per replay. Validation and replay state stay intact.
#[derive(Default)]
struct Rejections {
    since: Option<Instant>,
    count: u64,
    peak_us: u128,
}
impl Rejections {
    fn record(&mut self, now: Instant, elapsed: Duration) -> bool {
        self.count += 1;
        self.peak_us = self.peak_us.max(elapsed.as_micros());
        let start = *self.since.get_or_insert(now);
        if now.duration_since(start) >= Duration::from_secs(1) {
            self.flush();
            return true;
        }
        false
    }
    fn flush(&mut self) {
        if self.count > 0 {
            log::warn!(target:crate::diagnostics::TARGET,"envelope_not_accepted count={} processing_peak_us={}", self.count,self.peak_us);
            self.count = 0;
            self.peak_us = 0;
            self.since = None;
        }
    }
}
impl Drop for Rejections {
    fn drop(&mut self) {
        self.flush();
    }
}
#[test]
fn rejected_burst_is_aggregated_without_payloads() {
    let now = Instant::now();
    let mut r = Rejections::default();
    for i in 0..128 {
        assert!(!r.record(now, Duration::from_micros(i)));
    }
    assert_eq!((r.count, r.peak_us), (128, 127));
    assert!(r.record(now + Duration::from_secs(1), Duration::ZERO));
    assert_eq!(r.count, 0);
}

pub struct Mailbox {
    protection: Option<std::sync::Arc<Protection>>,
    allowed: Vec<std::sync::Arc<Protection>>,
    locked_peer: Option<PublicKey>,
    presence: Option<std::sync::Arc<std::sync::Mutex<crate::presence::Publisher>>>,
    instance: Option<String>,
    observer: Option<std::sync::Arc<crate::host_status::HostStatus>>,
    keys: Keys,
    peer: PublicKey,
    sinks: Vec<SplitSink<Socket, Message>>,
    streams: SelectAll<
        BoxStream<
            'static,
            (
                usize,
                std::result::Result<Message, tokio_tungstenite::tungstenite::Error>,
            ),
        >,
    >,
    seen: VecDeque<(String, u64)>,
    relay_indices: Vec<usize>,
    live: Vec<bool>,
    public_only: bool,
    pings: Vec<Option<(Vec<u8>, Instant)>>,
    peer_subscriptions: Vec<bool>,
    rejected: Rejections,
}
pub(crate) struct Protection {
    pub identity: std::sync::Arc<crate::secure::Identity>,
    pub peer: crate::secure::Peer,
}
impl Mailbox {
    fn replay_key(&self, signal: &Signal) -> String {
        format!(
            "{}:{}",
            signal
                .authenticated_peer
                .as_ref()
                .map_or(self.peer, |p| p.nostr),
            signal.replay_key()
        )
    }

    fn seal_signal(&self, signal: &Signal) -> Result<Event> {
        let Some(p) = &self.protection else {
            return seal(&self.keys, self.peer, signal);
        };
        protected_seal(&p.identity, &p.peer, signal)
    }
    fn unseal_signal(&self, event: &Event, now: u64) -> Result<Signal> {
        let Some(p) = &self.protection else {
            return unseal(&self.keys, self.peer, event, now);
        };
        ensure!(event.as_json().len() <= MAX_SIGNAL, "oversized Nostr event");
        let gift = UnwrappedGift::from_gift_wrap(&self.keys, event)?;
        let p = if self.allowed.is_empty() {
            p
        } else {
            self.allowed
                .iter()
                .find(|p| p.peer.nostr == gift.sender)
                .context("unpaired sender")?
        };
        let mut signal = protected_unseal(&p.identity, &p.peer, gift, now)?;
        signal.authenticated_peer = Some(p.peer.clone());
        Ok(signal)
    }

    pub async fn connect(keys: Keys, peer: PublicKey, relays: &[String]) -> Result<Self> {
        Self::connect_using(keys, peer, relays, None).await
    }
    // The production entry point always uses the normal public-root connector.
    // Private injection is used by isolated loopback TLS regression fixtures.
    async fn connect_using(
        keys: Keys,
        peer: PublicKey,
        relays: &[String],
        connector: Option<Connector>,
    ) -> Result<Self> {
        ensure!(
            (2..=4).contains(&relays.len()),
            "configure two to four independent Nostr relays"
        );
        let mut mailbox = Self::empty(keys, peer, false);
        mailbox.instance = Some(session_id()?);
        for (relay_index, relay) in relays.iter().enumerate() {
            log::info!(target:crate::diagnostics::TARGET,"relay={relay_index} websocket_connect=started");
            let url = url::Url::parse(relay)?;
            ensure!(
                url.scheme() == "wss" && url.username().is_empty() && url.password().is_none(),
                "Nostr relay must be a credential-free WSS URL"
            );
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_SIGNAL))
                .max_frame_size(Some(MAX_SIGNAL));
            if let Ok(Ok((socket, _))) = tokio::time::timeout(
                Duration::from_secs(5),
                connect_async_tls_with_config(relay, Some(config), true, connector.clone()),
            )
            .await
            {
                mailbox.attach(relay_index, socket).await;
            } else {
                log::warn!(target:crate::diagnostics::TARGET,"relay={relay_index} websocket_connect=failed");
            }
        }
        ensure!(
            !mailbox.sinks.is_empty(),
            "no configured Nostr relay could be reached"
        );
        Ok(mailbox)
    }
    fn empty(keys: Keys, peer: PublicKey, public_only: bool) -> Self {
        Self {
            protection: None,
            allowed: Vec::new(),
            locked_peer: None,
            presence: None,
            instance: None,
            observer: None,
            keys,
            peer,
            sinks: Vec::new(),
            streams: SelectAll::new(),
            seen: VecDeque::new(),
            relay_indices: Vec::new(),
            live: Vec::new(),
            public_only,
            pings: Vec::new(),
            peer_subscriptions: Vec::new(),
            rejected: Rejections::default(),
        }
    }
    async fn attach(&mut self, relay_index: usize, mut socket: Socket) -> bool {
        let request=serde_json::json!(["REQ","evoparseq",{"kinds":[1059],"#p":[self.keys.public_key().to_hex()],"limit":16}]).to_string();
        if !matches!(
            tokio::time::timeout(
                Duration::from_secs(3),
                socket.send(Message::Text(request.into()))
            )
            .await,
            Ok(Ok(()))
        ) {
            log::warn!(target:crate::diagnostics::TARGET,"relay={relay_index} subscription_write=failed");
            return false;
        }
        if self.public_only {
            let request = Message::Text(
                serde_json::json!(["REQ", PEER_LIST_SUBSCRIPTION,
                {"kinds":[10002],"authors":[self.peer.to_hex()],"limit":1}])
                .to_string()
                .into(),
            );
            if !matches!(
                tokio::time::timeout(Duration::from_secs(3), socket.send(request)).await,
                Ok(Ok(()))
            ) {
                return false;
            }
        }
        let index = self.sinks.len();
        let (sink, stream) = socket.split();
        self.sinks.push(sink);
        self.relay_indices.push(relay_index);
        self.live.push(true);
        self.pings.push(None);
        self.peer_subscriptions.push(self.public_only);
        self.streams
            .push(stream.map(move |item| (index, item)).boxed());
        log::info!(target:crate::diagnostics::TARGET,"relay={relay_index} websocket_connect=completed subscription_write=completed");
        true
    }
    /// Best effort on the already subscribed host inboxes, never peer discovery
    /// or ACK waits. These same inboxes are discoverable via the host's NIP-65.
    async fn publish_presence(&mut self, query: Option<&str>) {
        self.publish_presence_for(query, None).await;
    }
    async fn publish_presence_for(
        &mut self,
        query: Option<&str>,
        recipient: Option<&crate::secure::Peer>,
    ) {
        let Some(publisher) = &self.presence else {
            return;
        };
        let Ok(now) = unix_seconds() else { return };
        let lease = publisher
            .lock()
            .unwrap()
            .issue(now, Instant::now(), query.is_some());
        let Some(lease) = lease else { return };
        let id = query.unwrap_or(&lease.host_instance).to_string();
        let expires = lease.expires;
        let Ok(mut signal) = Signal::new(id, Body::Presence { lease }) else {
            return;
        };
        signal.expires = expires;
        let events: Vec<_> =
            if let (Some(recipient), Some(protection)) = (recipient, &self.protection) {
                protected_seal(&protection.identity, recipient, &signal)
                    .into_iter()
                    .collect()
            } else if !self.allowed.is_empty() {
                self.allowed
                    .iter()
                    .filter_map(|p| protected_seal(&p.identity, &p.peer, &signal).ok())
                    .collect()
            } else {
                self.seal_signal(&signal).into_iter().collect()
            };
        for event in events {
            let message = Message::Text(serde_json::json!(["EVENT", event]).to_string().into());
            let sends = self
                .sinks
                .iter_mut()
                .zip(&self.live)
                .filter(|(_, live)| **live)
                .map(|(sink, _)| {
                    let message = message.clone();
                    async move {
                        let _ =
                            tokio::time::timeout(Duration::from_millis(100), sink.send(message))
                                .await;
                    }
                });
            futures_util::future::join_all(sends).await;
        }
    }
    fn report_health(&self) {
        if let Some(observer) = &self.observer {
            let healthy = self.live.iter().zip(&self.pings).any(|(live, ping)| {
                *live
                    && ping
                        .as_ref()
                        .is_none_or(|(_, at)| at.elapsed() < Duration::from_secs(15))
            });
            observer.set_signaling(if healthy {
                crate::host_status::Signaling::Connected
            } else {
                crate::host_status::Signaling::Unavailable
            });
        }
    }
    pub async fn send(&mut self, signal: &Signal) -> Result<()> {
        let event = self.seal_signal(signal)?;
        let message = Message::Text(serde_json::json!(["EVENT", event]).to_string().into());
        let mut sent = false;
        for (index, sink) in self.sinks.iter_mut().enumerate() {
            if matches!(
                tokio::time::timeout(Duration::from_secs(3), sink.send(message.clone())).await,
                Ok(Ok(()))
            ) {
                sent = true;
                log::info!(target:crate::diagnostics::TARGET,"relay={} publication_socket_write=completed",self.relay_indices[index]);
            }
        }
        ensure!(sent, "all Nostr relay writes failed");
        Ok(())
    }
    pub async fn receive(&mut self, session: Option<&str>) -> Result<Signal> {
        if session.is_some() {
            tokio::time::timeout(Duration::from_secs(30), self.receive_inner(session)).await?
        } else {
            self.receive_inner(None).await
        }
    }
    async fn receive_inner(&mut self, session: Option<&str>) -> Result<Signal> {
        match self.receive_item(session, None, None).await? {
            Received::Signal(signal) => Ok(*signal),
            _ => bail!("unexpected relay control response"),
        }
    }
    async fn receive_item(
        &mut self,
        session: Option<&str>,
        ack: Option<(usize, EventId)>,
        query: Option<&str>,
    ) -> Result<Received> {
        loop {
            // A newly attached public inbox may replay many valid duplicates.
            // Bound synchronous parsing/decryption between media polls, including
            // successful replays. Never yield in the middle of replay validation.
            let maintenance =
                self.public_only && session.is_none() && ack.is_none() && query.is_none();
            let batch = if maintenance { 1 } else { 128 };
            for _ in 0..batch {
                self.report_health();
                let Some((index, message)) = self.streams.next().await else {
                    bail!("all Nostr relays closed");
                };
                let Ok(message) = message else {
                    self.live[index] = false;
                    continue;
                };
                let text = match message {
                    Message::Text(text) => text,
                    Message::Ping(bytes) => {
                        let _ = self.sinks[index].send(Message::Pong(bytes)).await;
                        continue;
                    }
                    Message::Close(_) => {
                        self.live[index] = false;
                        continue;
                    }
                    Message::Pong(bytes) => {
                        if self.pings[index]
                            .as_ref()
                            .is_some_and(|(nonce, _)| nonce.as_slice() == bytes.as_ref())
                        {
                            self.pings[index] = None;
                        }
                        continue;
                    }
                    _ => continue,
                };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                let Some(parts) = value.as_array() else {
                    continue;
                };
                crate::diagnostics::relay_control(self.relay_indices[index], parts);
                if query.is_some_and(|id| parts.get(1).is_some_and(|p| p == id))
                    || (self.public_only
                        && parts.get(1).is_some_and(|p| p == PEER_LIST_SUBSCRIPTION))
                {
                    if parts.first().is_some_and(|p| p == "CLOSED")
                        && parts.get(1).is_some_and(|p| p == PEER_LIST_SUBSCRIPTION)
                    {
                        self.peer_subscriptions[index] = false;
                    }
                    return Ok(Received::RelayControl(index, parts.clone()));
                }
                if let Some((expected_index, id)) = ack {
                    if index == expected_index
                        && parts.len() >= 4
                        && parts[0] == "OK"
                        && parts[1] == id.to_hex()
                    {
                        return Ok(Received::Acknowledged(
                            parts[2] == true,
                            automatic::rate_limited(parts),
                        ));
                    }
                }
                if self.public_only
                    && parts.first().is_some_and(|p| p == "CLOSED")
                    && parts.get(1).is_some_and(|p| p == "evoparseq")
                {
                    self.live[index] = false;
                }
                if parts.len() != 3 || parts[0] != "EVENT" || parts[1] != "evoparseq" {
                    continue;
                }
                let Ok(event) = serde_json::from_value::<Event>(parts[2].clone()) else {
                    continue;
                };
                let now = unix_seconds()?;
                let started = Instant::now();
                let Ok(signal) = self.unseal_signal(&event, now) else {
                    self.rejected.record(started, started.elapsed());
                    // A refresh can replay a whole inbox on each relay. The
                    // active host shares a single-thread runtime with media.
                    // Yield at the batch boundary after rejecting the event,
                    // before consuming any part of the next message.
                    if self.locked_peer.is_some() {
                        break;
                    }
                    continue;
                };
                if session.is_some_and(|s| s != signal.session)
                    && !matches!(signal.body, Body::PresenceQuery)
                {
                    continue;
                }
                if self.locked_peer.is_some_and(|peer| {
                    signal
                        .authenticated_peer
                        .as_ref()
                        .is_some_and(|p| p.nostr != peer)
                }) && !matches!(signal.body, Body::PresenceQuery)
                {
                    continue;
                }
                self.seen.retain(|(_, expires)| *expires > now);
                let key = self.replay_key(&signal);
                if self.seen.iter().any(|(seen, _)| seen == &key) {
                    continue;
                }
                // Preserve fresh replay entries; overload is rate-limited,
                // never a reason to terminate a healthy idle listener.
                if self.seen.len() >= 128 {
                    continue;
                }
                self.seen.push_back((key, signal.expires));
                if matches!(signal.body, Body::PresenceQuery) && self.presence.is_some() {
                    self.publish_presence_for(
                        Some(&signal.session),
                        signal.authenticated_peer.as_ref(),
                    )
                    .await;
                    continue;
                }
                return Ok(Received::Signal(Box::new(signal)));
            }
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn active_host_yields_between_ready_rejected_envelopes() {
        let host = Keys::generate();
        let peer = Keys::generate();
        let signal = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
        let message = |keys: &Keys| {
            let event = seal(keys, host.public_key(), &signal).unwrap();
            let text = serde_json::json!(["EVENT", "evoparseq", event]).to_string();
            (0usize, Ok(Message::Text(text.into())))
        };
        let mut inbox = Mailbox::empty(host.clone(), peer.public_key(), false);
        inbox.relay_indices.push(0);
        inbox.locked_peer = Some(peer.public_key());
        inbox.streams.push(
            futures_util::stream::iter([
                message(&Keys::generate()),
                message(&Keys::generate()),
                message(&peer),
            ])
            .boxed(),
        );
        // All three events are ready from the first poll. Each rejection
        // must return control to the runtime before reading the next one.
        let mut receive = std::pin::pin!(inbox.receive(None));
        for _ in 0..2 {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(std::future::Future::poll(receive.as_mut(), &mut cx).is_pending());
        }
        assert_eq!(receive.await.unwrap().session, signal.session);
    }

    #[tokio::test]
    async fn tls_relays_deliver_only_paired_fresh_messages_and_suppress_duplicates() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::sync::Arc;
        use tokio::{net::TcpListener, sync::broadcast};
        let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let der = CertificateDer::from(certificate.cert.der().to_vec());
        let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            certificate.key_pair.serialize_der(),
        ));
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], private)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der).unwrap();
        let client = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = Connector::Rustls(Arc::new(client));
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let (bus, _) = broadcast::channel::<String>(512);
        let mut relays = Vec::new();
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            relays.push(format!(
                "wss://localhost:{}",
                listener.local_addr().unwrap().port()
            ));
            let acceptor = acceptor.clone();
            let bus = bus.clone();
            tasks.push(tokio::spawn(async move {
                while let Ok((tcp,_))=listener.accept().await {
                    let acceptor=acceptor.clone();let bus=bus.clone();let mut messages=bus.subscribe();
                    tokio::spawn(async move {
                        let Ok(tls)=acceptor.accept(tcp).await else {return;};
                        let Ok(mut socket)=tokio_tungstenite::accept_async(tls).await else {return;};
                        loop {tokio::select! {
                            incoming=socket.next()=>{
                                let Some(Ok(Message::Text(text)))=incoming else {return;};
                                let value:serde_json::Value=serde_json::from_str(&text).unwrap();
                                if value[0]=="EVENT" {let _=bus.send(serde_json::json!(["EVENT","evoparseq",value[1]]).to_string());}
                                else {assert_eq!(value[0],"REQ");assert_eq!(value[2]["kinds"][0],1059);}
                            }
                            outgoing=messages.recv()=>{
                                let Ok(message)=outgoing else {return;};
                                if socket.send(Message::Text(message.into())).await.is_err(){return;}
                            }
                        }}
                    });
                }
            }));
        }
        let a = Keys::generate();
        let b = Keys::generate();
        let unpaired = Keys::generate();
        let mut am =
            Mailbox::connect_using(a.clone(), b.public_key(), &relays, Some(connector.clone()))
                .await
                .unwrap();
        let mut bm =
            Mailbox::connect_using(b.clone(), a.public_key(), &relays, Some(connector.clone()))
                .await
                .unwrap();
        tokio::time::pause();
        tokio::select! {
            result=bm.receive(None)=>panic!("idle listener ended: {}",result.err().unwrap()),
            _=tokio::time::sleep(Duration::from_secs(31))=>{},
        }
        assert!(bm.receive(Some("absent-session")).await.is_err());
        tokio::time::resume();
        for _ in 0..140 {
            bus.send("{}".into()).unwrap();
        }
        for noise in [
            "not-json",
            "{}",
            "[\"NOTICE\",\"fixture\"]",
            "[\"EVENT\",\"other\",{}]",
            "[\"EVENT\",\"evoparseq\",{}]",
        ] {
            bus.send(noise.into()).unwrap();
        }
        let first = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
        let alien = seal(&unpaired, b.public_key(), &first).unwrap();
        bus.send(serde_json::json!(["EVENT", "evoparseq", alien]).to_string())
            .unwrap();
        am.send(&first).await.unwrap();
        assert_eq!(
            bm.receive(Some(&first.session)).await.unwrap().session,
            first.session
        );
        // The same gift arrives via both relays and is sent again: only a new
        // inner session/type may be accepted, independent of the outer event ID.
        am.send(&first).await.unwrap();
        let second = Signal::new(session_id().unwrap(), Body::Unavailable).unwrap();
        am.send(&second).await.unwrap();
        assert_eq!(bm.receive(None).await.unwrap().session, second.session);
        let response = Signal::new(second.session.clone(), Body::Reject).unwrap();
        bm.send(&response).await.unwrap();
        assert_eq!(
            am.receive(Some(&second.session)).await.unwrap().session,
            second.session
        );
        assert!(Mailbox::connect(a.clone(), b.public_key(), &[])
            .await
            .is_err());
        for url in ["ws://localhost", "wss://user:secret@localhost", "invalid"] {
            assert!(
                Mailbox::connect(a.clone(), b.public_key(), &[url.into(), relays[0].clone()])
                    .await
                    .is_err()
            );
        }
        let dead = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = dead.local_addr().unwrap().port();
        drop(dead);
        let unavailable = vec![format!("wss://localhost:{port}"); 2];
        assert!(
            Mailbox::connect_using(a, b.public_key(), &unavailable, Some(connector))
                .await
                .is_err()
        );
        for task in tasks {
            task.abort();
        }
    }
    #[test]
    fn protected_mailboxes_reject_legacy_plaintext_and_wrong_p384_sender() {
        let a = crate::secure::Identity::generate();
        let b = crate::secure::Identity::generate();
        let ap = crate::secure::Peer::parse(&a.public.to_string()).unwrap();
        let bp = crate::secure::Peer::parse(&b.public.to_string()).unwrap();
        let mut sender = Mailbox::empty(a.keys.clone(), b.keys.public_key(), false);
        let mut receiver = Mailbox::empty(b.keys.clone(), a.keys.public_key(), false);
        let signal = Signal::new(session_id().unwrap(), Body::Discover).unwrap();
        let legacy = seal(&a.keys, b.keys.public_key(), &signal).unwrap();
        sender.protection = Some(std::sync::Arc::new(Protection {
            identity: a.into(),
            peer: bp,
        }));
        receiver.protection = Some(std::sync::Arc::new(Protection {
            identity: b.into(),
            peer: ap,
        }));
        assert!(receiver
            .unseal_signal(&legacy, unix_seconds().unwrap())
            .is_err());
        let sealed = sender.seal_signal(&signal).unwrap();
        assert!(matches!(
            receiver
                .unseal_signal(&sealed, unix_seconds().unwrap())
                .unwrap()
                .body,
            Body::Discover
        ));
        assert!(receiver.unseal_signal(&sealed, signal.expires).is_err());
    }
    #[test]
    fn synthetic_pairing_encryption_expiry_and_sender_authentication() {
        let a = Keys::generate();
        let b = Keys::generate();
        let c = Keys::generate();
        let s = Signal::new(
            session_id().unwrap(),
            Body::Connect {
                host_instance: session_id().unwrap(),
                route: 0,
                stream: crate::config::Video::default().into(),
            },
        )
        .unwrap();
        let event = seal(&a, b.public_key(), &s).unwrap();
        assert!(!event.as_json().contains("evoparseq"));
        let result = unseal(&b, a.public_key(), &event, unix_seconds().unwrap()).unwrap();
        assert_eq!(result.session, s.session);
        assert!(unseal(&c, a.public_key(), &event, unix_seconds().unwrap()).is_err());
        assert!(unseal(&b, c.public_key(), &event, unix_seconds().unwrap()).is_err());
        assert!(unseal(&b, a.public_key(), &event, s.expires).is_err());
        assert!(s.validate(s.expires - 91).is_err());
        for invalid in [
            Signal {
                protocol: "other".into(),
                ..s.clone()
            },
            Signal {
                version: 99,
                ..s.clone()
            },
            Signal {
                session: "bad".into(),
                ..s.clone()
            },
            Signal {
                body: Body::Connect {
                    host_instance: session_id().unwrap(),
                    route: 5,
                    stream: crate::config::Video::default().into(),
                },
                ..s.clone()
            },
        ] {
            assert!(invalid.validate(unix_seconds().unwrap()).is_err());
        }
        assert_ne!(
            s.replay_key(),
            Signal {
                body: Body::Reject,
                ..s
            }
            .replay_key()
        );
    }
}
