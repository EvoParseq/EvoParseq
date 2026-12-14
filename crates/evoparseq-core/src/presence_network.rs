//! Read-only NIP-65 discovery plus one shared, bounded presence socket pool.
//! Never advertises the client's inbox or competes with session discovery/cache.
use super::*;
use crate::presence::{Entry, Tracker, HEARTBEAT, QUERY_TIMEOUT};
use futures_util::{
    future::AbortHandle,
    stream::{BoxStream, SelectAll, SplitSink},
};
use std::collections::BTreeSet;

type Incoming = BoxStream<
    'static,
    (
        String,
        u64,
        std::result::Result<Message, tokio_tungstenite::tungstenite::Error>,
    ),
>;
struct Relay {
    sink: SplitSink<Socket, Message>,
    abort: AbortHandle,
    generation: u64,
    ready: bool,
    confirmed: Instant,
    ping: Option<(Vec<u8>, Instant)>,
    next_ping: Instant,
}
struct Host {
    peer: crate::secure::Peer,
    tracker: Tracker,
    urls: Vec<String>,
    next_lookup: Instant,
    looking: bool,
    next_probe: Instant,
    nonce: Option<(String, Instant)>,
}
struct Monitor {
    identity: crate::secure::Identity,
    hosts: Vec<Host>,
    relays: BTreeMap<String, Relay>,
    streams: SelectAll<Incoming>,
    generation: u64,
}
impl Drop for Monitor {
    fn drop(&mut self) {
        for relay in self.relays.values() {
            relay.abort.abort();
        }
    }
}
impl Monitor {
    fn new(identity: crate::secure::Identity, peers: Vec<crate::secure::Peer>) -> Result<Self> {
        ensure!(peers.len() <= 64, "too many presence peers");
        let mut unique = BTreeSet::new();
        ensure!(
            peers.iter().all(|p| unique.insert(p.nostr)),
            "duplicate presence address"
        );
        let now = Instant::now();
        Ok(Self {
            identity,
            hosts: peers
                .into_iter()
                .map(|peer| Host {
                    peer,
                    tracker: Tracker::default(),
                    urls: Vec::new(),
                    next_lookup: now,
                    looking: false,
                    next_probe: now,
                    nonce: None,
                })
                .collect(),
            relays: BTreeMap::new(),
            streams: SelectAll::new(),
            generation: 0,
        })
    }
    fn prune(&mut self) {
        self.relays.retain(|url, relay| {
            let keep = self.hosts.iter().any(|h| h.urls.contains(url));
            if !keep {
                relay.abort.abort();
            }
            keep
        });
    }
    fn attach(&mut self, url: String, socket: Socket) {
        if self.relays.get(&url).is_some_and(|r| r.ready) {
            return;
        }
        if let Some(old) = self.relays.remove(&url) {
            old.abort.abort();
        }
        let (sink, stream) = socket.split();
        self.generation += 1;
        let generation = self.generation;
        let (abort, registration) = AbortHandle::new_pair();
        let source = url.clone();
        let stream = futures_util::stream::Abortable::new(stream, registration)
            .map(move |message| (source.clone(), generation, message))
            .boxed();
        self.streams.push(stream);
        self.relays.insert(
            url,
            Relay {
                sink,
                abort,
                generation,
                ready: false,
                confirmed: Instant::now(),
                ping: None,
                next_ping: Instant::now(),
            },
        );
    }
    fn snapshot(&self, now: u64, monotonic: Instant) -> Vec<Entry> {
        self.hosts
            .iter()
            .map(|host| {
                let healthy = host.urls.iter().any(|url| {
                    self.relays.get(url).is_some_and(|r| {
                        r.ready
                            && monotonic.saturating_duration_since(r.confirmed)
                                < Duration::from_secs(45)
                    })
                });
                host.tracker
                    .view(host.peer.to_string(), healthy, now, monotonic)
            })
            .collect()
    }
    async fn incoming(
        &mut self,
        url: String,
        generation: u64,
        message: std::result::Result<Message, tokio_tungstenite::tungstenite::Error>,
    ) {
        let Some(relay) = self
            .relays
            .get_mut(&url)
            .filter(|r| r.generation == generation)
        else {
            return;
        };
        match message {
            Ok(Message::Pong(bytes)) => {
                if relay
                    .ping
                    .as_ref()
                    .is_some_and(|(nonce, _)| nonce.as_slice() == bytes.as_ref())
                {
                    relay.ping = None;
                    relay.confirmed = Instant::now();
                }
            }
            Ok(Message::Ping(bytes)) => {
                let _ = tokio::time::timeout(
                    Duration::from_millis(100),
                    relay.sink.send(Message::Pong(bytes)),
                )
                .await;
            }
            Ok(Message::Text(text)) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    return;
                };
                let Some(parts) = value.as_array() else {
                    return;
                };
                if parts.len() >= 2 && parts[1] == "evoparseq-presence" {
                    if parts[0] == "EOSE" {
                        relay.ready = true;
                        relay.confirmed = Instant::now();
                        return;
                    }
                    if parts[0] == "CLOSED" {
                        relay.ready = false;
                        return;
                    }
                }
                if parts.len() != 3 || parts[0] != "EVENT" || parts[1] != "evoparseq-presence" {
                    return;
                }
                let Ok(event) = serde_json::from_value::<Event>(parts[2].clone()) else {
                    return;
                };
                if event.as_json().len() > MAX_SIGNAL {
                    return;
                }
                let Ok(gift) =
                    super::super::UnwrappedGift::from_gift_wrap(&self.identity.keys, &event)
                else {
                    return;
                };
                let Some(host) = self
                    .hosts
                    .iter_mut()
                    .find(|h| h.peer.nostr == gift.sender && h.urls.contains(&url))
                else {
                    return;
                };
                let Ok(now) = unix_seconds() else { return };
                let Ok(signal) =
                    super::super::protected_unseal(&self.identity, &host.peer, gift, now)
                else {
                    return;
                };
                if let Body::Presence { lease } = signal.body {
                    let monotonic = Instant::now();
                    let solicited = host.nonce.as_ref().is_some_and(|(id, issued)| {
                        *id == signal.session
                            && monotonic.saturating_duration_since(*issued) < QUERY_TIMEOUT
                    });
                    if host.tracker.accept(lease, now, monotonic, solicited) {
                        relay.ready = true;
                        relay.confirmed = monotonic;
                    }
                }
            }
            Err(_) | Ok(Message::Close(_)) => {
                relay.ready = false;
                relay.abort.abort();
            }
            _ => {}
        }
    }
    async fn probe(&mut self) {
        let now = Instant::now();
        let mut messages: BTreeMap<String, Vec<Message>> = BTreeMap::new();
        for host in &mut self.hosts {
            if host.next_probe > now || host.urls.is_empty() {
                continue;
            }
            host.next_probe = now + HEARTBEAT;
            let Ok(id) = session_id() else { continue };
            let Ok(signal) = Signal::new(id.clone(), Body::PresenceQuery) else {
                continue;
            };
            let Ok(event) = super::super::protected_seal(&self.identity, &host.peer, &signal)
            else {
                continue;
            };
            host.nonce = Some((id, now));
            let message = Message::Text(json!(["EVENT", event]).to_string().into());
            for url in &host.urls {
                messages
                    .entry(url.clone())
                    .or_default()
                    .push(message.clone());
            }
        }
        let sends = self.relays.iter_mut().map(|(url, relay)| {
            let mut messages = messages.remove(url).unwrap_or_default();
            if relay.ping.as_ref().is_some_and(|(_, sent)| {
                now.saturating_duration_since(*sent) >= Duration::from_secs(15)
            }) {
                relay.ready = false;
            }
            if relay.ping.is_none() && now >= relay.next_ping {
                if let Ok(nonce) = session_id() {
                    let nonce = nonce.into_bytes();
                    messages.push(Message::Ping(nonce.clone().into()));
                    relay.ping = Some((nonce, now));
                    relay.next_ping = now + Duration::from_secs(15);
                }
            }
            async move {
                let result = tokio::time::timeout(Duration::from_millis(100), async {
                    for message in messages {
                        relay.sink.send(message).await?;
                    }
                    Ok::<_, tokio_tungstenite::tungstenite::Error>(())
                })
                .await;
                if !matches!(result, Ok(Ok(()))) {
                    relay.ready = false;
                    relay.abort.abort();
                }
            }
        });
        futures_util::future::join_all(sends).await;
    }
}
async fn discover(
    network: &Network,
    peer: PublicKey,
    client: PublicKey,
    anchors: &[String],
) -> Result<Vec<(String, Socket)>> {
    let mut queries = stream::iter(anchors.iter().cloned().map(|url| async move {
        tokio::time::timeout(Duration::from_secs(3), peer_list(network, &url, peer))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
    }))
    .buffer_unordered(3);
    let mut latest = None;
    while let Some(event) = queries.next().await {
        if let Some(event) = event {
            if newer_event(&event, latest.as_ref()) {
                latest = Some(event);
            }
        }
    }
    let list = latest.context("no signed host relay list")?;
    let urls = policy::inbox_list(&list, peer, unix_seconds()?)?;
    if urls.is_empty() {
        return Ok(Vec::new());
    }
    let sockets=stream::iter(urls.into_iter().map(|url|async move {
        let mut socket=network.open(&url).await?;
        socket.send(Message::Text(json!(["REQ","evoparseq-presence",{"kinds":[1059],"#p":[client.to_hex()],"limit":16}]).to_string().into())).await?;
        Ok::<_,anyhow::Error>((url,socket))
    })).buffer_unordered(4).filter_map(|s|async{s.ok()}).take(2).collect::<Vec<_>>().await;
    ensure!(!sockets.is_empty(), "host presence inbox unreachable");
    Ok(sockets)
}
pub(crate) async fn monitor(
    identity: crate::secure::Identity,
    peers: Vec<crate::secure::Peer>,
    emit: impl FnMut(Vec<Entry>) -> bool,
) -> Result<()> {
    monitor_using(
        identity,
        peers,
        Network::default(),
        BOOTSTRAPS.iter().map(|s| s.to_string()).collect(),
        emit,
    )
    .await
}
pub(super) async fn monitor_using(
    identity: crate::secure::Identity,
    peers: Vec<crate::secure::Peer>,
    network: Network,
    anchors: Vec<String>,
    mut emit: impl FnMut(Vec<Entry>) -> bool,
) -> Result<()> {
    let mut state = Monitor::new(identity, peers)?;
    let mut lookups = JoinSet::new();
    let mut last = None;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let now = Instant::now();
        for (index, host) in state.hosts.iter_mut().enumerate() {
            if lookups.len() >= 4 {
                break;
            }
            if host.looking || host.next_lookup > now {
                continue;
            }
            host.looking = true;
            let peer = host.peer.nostr;
            let client = state.identity.keys.public_key();
            let network = network.clone();
            let anchors = anchors.clone();
            lookups.spawn(async move {
                (
                    index,
                    tokio::time::timeout(
                        Duration::from_secs(12),
                        discover(&network, peer, client, &anchors),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok),
                )
            });
        }
        tokio::select! {
            Some(Ok((index,result)))=lookups.join_next(),if !lookups.is_empty()=>{
                let host=&mut state.hosts[index];host.looking=false;host.next_lookup=Instant::now()+Duration::from_secs(60);
                if let Some(sockets)=result {
                    host.urls=sockets.iter().map(|(url,_)|url.clone()).collect();host.next_probe=Instant::now();
                    state.prune();
                    for (url,socket) in sockets {state.attach(url,socket);}
                }
            }
            Some((url,generation,message))=state.streams.next(),if !state.streams.is_empty()=>state.incoming(url,generation,message).await,
            _=tick.tick()=>{
                state.probe().await;
                // Closed streams never count as liveness. Reconnect promptly;
                // failed/slow discovery never blocks live reads of other hosts.
                let dead:Vec<_>=state.relays.iter().filter(|(_,r)|!r.ready && r.confirmed.elapsed()>Duration::from_secs(15)).map(|(u,_)|u.clone()).collect();
                for url in dead {if let Some(relay)=state.relays.remove(&url){relay.abort.abort();}
                    for host in &mut state.hosts {if host.urls.contains(&url){host.next_lookup=Instant::now();}}
                }
            }
        }
        let snapshot = state.snapshot(unix_seconds()?, Instant::now());
        if last.as_ref() != Some(&snapshot) && emit(snapshot.clone()) {
            last = Some(snapshot);
        }
    }
}
