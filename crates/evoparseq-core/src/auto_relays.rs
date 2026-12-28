//! Automatic Nostr relay discovery for the independent experimental transport.
//! Three shared, public bootstrap relays carry signed NIP-65 advertisements;
//! NIP-66 feeds supply untrusted candidates. Neither is a media path.
use super::{
    seal, session_id, unix_seconds, Body, Mailbox, Received, Signal, Socket, MAX_SIGNAL,
    PEER_LIST_SUBSCRIPTION,
};
use crate::relay_policy::{self as policy, BOOTSTRAPS, CATALOGUES, MAX_CANDIDATES, TARGET};
use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::{stream, FutureExt, SinkExt, StreamExt};
use nostr::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    task::JoinSet,
};
use tokio_tungstenite::{
    client_async_tls_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
};

#[path = "presence_network.rs"]
pub(crate) mod presence_network;

const IO_TIMEOUT: Duration = Duration::from_secs(8);
const HEALTH_INTERVAL: Duration = Duration::from_secs(15);
const CACHE_LIMIT: usize = 128 * 1024;
const MAX_PUBLICATIONS: usize = 2 * (TARGET + BOOTSTRAPS.len());
type ReusableSocket = (String, Box<Socket>, Instant);
// An explicit NIP-20 rate limit applies to writes, not to the existing subscription.
struct Limited(String);
impl std::fmt::Debug for Limited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl std::fmt::Display for Limited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("relay publication rate limited")
    }
}
impl std::error::Error for Limited {}
pub(super) fn rate_limited(parts: &[Value]) -> bool {
    parts.get(2) == Some(&Value::Bool(false))
        && parts
            .get(3)
            .and_then(Value::as_str)
            .is_some_and(|s| crate::diagnostics::reason(s) == "rate-limited")
}
type Publication = (EventId, bool, Result<Option<ReusableSocket>>);
enum StartupResult {
    Probe(String, Result<(u64, Box<Socket>)>),
    Catalogue(Result<Vec<String>>),
}

#[cfg(test)]
#[path = "auto_relay_tests.rs"]
mod tests;

// The session driver borrows this owner across ICE. Only after exchange
// completes may the mailbox move to the signaling reactor. Its original
// sockets, replay guards and peer lock come back together on disconnect.
pub(crate) struct SessionInbox {
    local: Option<Inbox>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
    remote: Option<Arc<tokio::sync::Mutex<Option<Inbox>>>>,
}
impl SessionInbox {
    pub(crate) fn new(inbox: Inbox) -> Self {
        Self {
            local: Some(inbox),
            stop: None,
            task: None,
            remote: None,
        }
    }

    pub(crate) fn local(&mut self) -> &mut Inbox {
        self.local
            .as_mut()
            .expect("ICE owns the inbox until maintenance")
    }

    pub(crate) async fn maintain(&mut self) {
        let manual = match self.local() {
            Inbox::Automatic(inbox) => {
                if inbox.executor.is_none() {
                    inbox.executor = RefreshExecutor::start().await;
                }
                None
            }
            Inbox::Manual(m) if m.presence.is_none() => return,
            Inbox::Manual(_) => RefreshExecutor::start().await,
        };
        let executor = match self.local() {
            Inbox::Automatic(inbox) => inbox.executor.as_ref(),
            Inbox::Manual(_) => manual.as_ref(),
        };
        log::info!(target:crate::diagnostics::TARGET,"relay_maintenance_isolated={}",executor.is_some());
        let Some(handle) = executor.map(|e| e.handle.clone()) else {
            // Resource exhaustion must not disconnect an authenticated peer.
            if self.local().maintain().await.is_err() {
                log::warn!(target:crate::diagnostics::TARGET,"relay_maintenance_failed isolated=false");
            }
            return;
        };
        self.launch(handle, manual);
    }

    fn launch(&mut self, handle: tokio::runtime::Handle, manual: Option<RefreshExecutor>) {
        let (stop, stopped) = tokio::sync::oneshot::channel();
        self.stop = Some(stop);
        // Keep ownership outside the task. This lock is taken once per
        // session, never on a media packet, and is released even on abort.
        let remote = Arc::new(tokio::sync::Mutex::new(self.local.take()));
        self.remote = Some(remote.clone());
        self.task = Some(handle.spawn(async move {
            let _lifetime = manual;
            let mut slot=remote.lock().await;
            let inbox=slot.as_mut().expect("single signaling reader");
            tokio::select! {
                biased;
                _ = stopped => {},
                result = inbox.maintain() => if result.is_err(){log::warn!(target:crate::diagnostics::TARGET,"relay_maintenance_failed isolated=true");},
            }
            inbox.mailbox_mut().rejected.flush();
        }));
    }

    pub(crate) async fn finish(mut self) -> Result<Inbox> {
        drop(self.stop.take());
        if let Some(task) = self.task.take() {
            if task.await.is_err() {
                log::warn!(target:crate::diagnostics::TARGET,"relay_maintenance_interrupted=true");
            }
        }
        if let Some(remote) = self.remote.take() {
            self.local = remote.lock().await.take();
        }
        self.local.take().context("missing signaling mailbox")
    }
}

pub(crate) enum Inbox {
    Manual(Box<Mailbox>),
    Automatic(Box<AutoMailbox>),
}
impl Inbox {
    pub(crate) fn permit_clients(&mut self, additional: &[String]) -> Result<()> {
        let mailbox = self.mailbox_mut();
        let primary = mailbox
            .protection
            .as_ref()
            .context("missing protected host identity")?
            .clone();
        crate::config::validate_peers(&primary.peer.to_string(), additional)?;
        mailbox.allowed = vec![primary.clone()];
        for key in additional {
            mailbox.allowed.push(Arc::new(super::Protection {
                identity: primary.identity.clone(),
                peer: crate::secure::Peer::parse(key)?,
            }));
        }
        Ok(())
    }
    fn select_sender(&mut self, signal: &Signal) -> Result<()> {
        let Some(peer) = &signal.authenticated_peer else {
            return Ok(());
        };
        let mailbox = self.mailbox_mut();
        ensure!(
            mailbox
                .locked_peer
                .is_none_or(|locked| locked == peer.nostr),
            "another client already owns this session"
        );
        if mailbox.peer != peer.nostr {
            let selected = mailbox
                .allowed
                .iter()
                .find(|p| p.peer.nostr == peer.nostr)
                .context("unpaired signal sender")?
                .clone();
            mailbox.peer = selected.peer.nostr;
            mailbox.protection = Some(selected);
        }
        Ok(())
    }
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) fn lock_client(&mut self, locked: bool) {
        let mailbox = self.mailbox_mut();
        mailbox.locked_peer = locked.then_some(mailbox.peer);
    }
    pub(crate) fn protection(&self) -> Option<&Arc<super::Protection>> {
        match self {
            Self::Manual(m) => m.protection.as_ref(),
            Self::Automatic(m) => m.mailbox.protection.as_ref(),
        }
    }
    pub(crate) async fn open_secure(
        identity: crate::secure::Identity,
        peer: crate::secure::Peer,
        relays: Option<&[String]>,
        cache: &Path,
    ) -> Result<Self> {
        let protection = Arc::new(super::Protection {
            identity: identity.into(),
            peer,
        });
        match relays {
            Some(urls) => {
                let mut m = Mailbox::connect(
                    protection.identity.keys.clone(),
                    protection.peer.nostr,
                    urls,
                )
                .await?;
                m.protection = Some(protection);
                Ok(Self::Manual(Box::new(m)))
            }
            None => Ok(Self::Automatic(Box::new(
                AutoMailbox::connect(protection, cache).await?,
            ))),
        }
    }

    #[cfg(any(feature = "host-capture", test))]
    pub(crate) fn instance(&self) -> Result<&str> {
        let mailbox = match self {
            Self::Manual(mailbox) => mailbox,
            Self::Automatic(mailbox) => &mailbox.mailbox,
        };
        mailbox
            .instance
            .as_deref()
            .context("missing local instance")
    }
    pub(crate) async fn request(
        &mut self,
        id: &str,
        route: u8,
        stream: impl Into<crate::config::Stream>,
    ) -> Result<()> {
        let stream = stream.into();
        match self {
            Self::Automatic(mailbox) => {
                let destinations = mailbox.destinations().await?;
                let peer = mailbox
                    .cache
                    .peer
                    .as_ref()
                    .context("missing signed peer metadata")?;
                let instance = policy::host_instance(peer, mailbox.mailbox.peer, unix_seconds()?)?;
                let signal = mailbox.with_reply_inbox(Signal::new(
                    id.into(),
                    Body::Connect {
                        host_instance: instance,
                        route,
                        stream,
                    },
                )?)?;
                mailbox.send_to(destinations, &signal).await
            }
            Self::Manual(mailbox) => {
                mailbox
                    .send(&Signal::new(id.into(), Body::Discover)?)
                    .await?;
                let response = mailbox.receive(Some(id)).await?;
                let Body::Challenge { host_instance } = response.body else {
                    bail!("expected authenticated host challenge")
                };
                mailbox
                    .send(&Signal::new(
                        id.into(),
                        Body::Connect {
                            host_instance,
                            route,
                            stream,
                        },
                    )?)
                    .await
            }
        }
    }
    pub(crate) async fn offer(
        &mut self,
        id: &str,
        route: u8,
        stream: impl Into<crate::config::Stream>,
    ) -> Result<Signal> {
        let stream = stream.into();
        if matches!(self, Self::Manual(_)) {
            return tokio::time::timeout(
                Duration::from_secs(30),
                self.wait_offer(id, route, stream),
            )
            .await?;
        }
        // The optional Tailcat listener has an eight-second startup deadline.
        let wait = if route == crate::route::TAILCAT_ID {
            10
        } else {
            4
        };
        let result = self
            .retry_offer(id, route, stream, Duration::from_secs(wait))
            .await;
        if let Self::Automatic(m) = self {
            m.startup_probes = JoinSet::new();
        }
        result
    }
    async fn retry_offer(
        &mut self,
        id: &str,
        route: u8,
        stream: crate::config::Stream,
        first_wait: Duration,
    ) -> Result<Signal> {
        if let Ok(result) =
            tokio::time::timeout(first_wait, self.wait_offer(id, route, stream.clone())).await
        {
            return result;
        }
        // A duplicate Connect with the same instance and session is replay-filtered.
        log::warn!(target:crate::diagnostics::TARGET,"offer_wait=retry attempt=2 reason=no_response");
        tokio::time::timeout(Duration::from_secs(8), async {
            if let Self::Automatic(m) = self {
                m.peer_observed = false;
                let refresh = m.recipient().await;
                // The original offer may arrive during the metadata query.
                // Keep its session in that case, since the host awaits its answer.
                if let Some(offer) = m.take_pending(Some(id))? {
                    if matches!(
                        offer.body,
                        Body::Offer { .. } | Body::Reject | Body::Unavailable
                    ) {
                        return Ok(offer);
                    }
                }
                refresh?;
            }
            let next = session_id()?;
            self.request(&next, route, stream.clone()).await?;
            self.wait_offer(&next, route, stream).await
        })
        .await?
    }
    async fn wait_offer(
        &mut self,
        id: &str,
        route: u8,
        stream: crate::config::Stream,
    ) -> Result<Signal> {
        let first = if matches!(self, Self::Automatic(_)) {
            match tokio::time::timeout(Duration::from_millis(750), self.receive(Some(id))).await {
                Ok(result) => result?,
                Err(_) => {
                    // A reachable bootstrap can still hold an older signed
                    // instance. One authenticated liveness exchange repairs
                    // that case without slowing the normal offer path.
                    if let Self::Automatic(mailbox) = self {
                        mailbox.queue_discovery(id)?;
                    }
                    self.receive(Some(id)).await?
                }
            }
        } else {
            self.receive(Some(id)).await?
        };
        if let Body::Challenge { host_instance } = first.body {
            let signal = Signal::new(
                id.into(),
                Body::Connect {
                    host_instance,
                    route,
                    stream,
                },
            )?;
            let signal = match self {
                Self::Automatic(m) => m.with_reply_inbox(signal)?,
                Self::Manual(_) => signal,
            };
            self.send(&signal).await?;
            self.receive(Some(id)).await
        } else {
            Ok(first)
        }
    }
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) fn reoffer(&mut self, offer: &Signal) {
        if let Self::Automatic(m) = self {
            let queued = m.queue_peer(offer).is_ok();
            log::info!(target:crate::diagnostics::TARGET,"offer_probe_reply queued={queued}");
        }
    }
    pub(crate) async fn send(&mut self, signal: &Signal) -> Result<()> {
        match self {
            Self::Manual(m) => m.send(signal).await,
            Self::Automatic(m) => m.send(signal).await,
        }
    }
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) fn observe(&mut self, status: Arc<crate::host_status::HostStatus>) {
        self.mailbox_mut().observer = Some(status);
        self.mailbox_mut().report_health();
    }
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) fn observer(&mut self) -> Option<Arc<crate::host_status::HostStatus>> {
        self.mailbox_mut().observer.clone()
    }
    fn mailbox_mut(&mut self) -> &mut Mailbox {
        match self {
            Self::Manual(m) => m,
            Self::Automatic(m) => &mut m.mailbox,
        }
    }
    #[cfg(any(feature = "host-capture", test))]
    pub(crate) async fn presence(&mut self, state: crate::presence::State) {
        let mailbox = self.mailbox_mut();
        if let Some(observer) = &mailbox.observer {
            observer.set_active(state == crate::presence::State::Busy);
        }
        if mailbox.presence.is_none() {
            if let Some(instance) = &mailbox.instance {
                mailbox.presence = Some(Arc::new(std::sync::Mutex::new(
                    crate::presence::Publisher::new(instance.clone()),
                )));
            }
        }
        if let Some(publisher) = &mailbox.presence {
            publisher.lock().unwrap().set(state);
        }
        mailbox.publish_presence(None).await;
    }
    pub(crate) async fn receive(&mut self, session: Option<&str>) -> Result<Signal> {
        let signal = if session.is_some() {
            tokio::time::timeout(Duration::from_secs(30), self.receive_with_presence(session))
                .await?
        } else {
            self.receive_with_presence(None).await
        }?;
        self.select_sender(&signal)?;
        if let Self::Automatic(m) = self {
            m.observe_reply_inbox(&signal);
        }
        Ok(signal)
    }
    async fn receive_with_presence(&mut self, session: Option<&str>) -> Result<Signal> {
        loop {
            let due = self
                .mailbox_mut()
                .presence
                .as_ref()
                .map(|p| p.lock().unwrap().due);
            let receive = async {
                match self {
                    Self::Manual(m) => m.receive(session).await,
                    Self::Automatic(m) => m.receive(session).await,
                }
            };
            if let Some(due) = due {
                tokio::select! {
                    result=receive=>return result,
                    _=tokio::time::sleep_until(due.into())=>{}
                }
                self.mailbox_mut().publish_presence(None).await;
            } else {
                return receive.await;
            }
        }
    }
    pub(crate) async fn maintain(&mut self) -> Result<()> {
        if matches!(self, Self::Manual(_)) && self.mailbox_mut().presence.is_none() {
            return std::future::pending().await;
        }
        loop {
            // Signaling loss cannot stop an authenticated media path. The same
            // receiver services presence during both candidate exchange and idle.
            if self.receive(None).await.is_err() {
                log::warn!(target:crate::diagnostics::TARGET,"relay_maintenance=degraded");
                tokio::time::sleep(HEALTH_INTERVAL).await;
            }
            tokio::task::yield_now().await;
        }
    }
}

#[derive(Clone, Default)]
struct Network {
    #[cfg(test)]
    fixture: Option<FixtureNetwork>,
}
impl Network {
    async fn addresses(url: &url::Url) -> Result<Vec<std::net::SocketAddr>> {
        let port = url.port_or_known_default().context("relay port missing")?;
        let addresses = match url.host().context("relay hostname missing")? {
            url::Host::Ipv4(ip) => vec![std::net::SocketAddr::new(ip.into(), port)],
            url::Host::Ipv6(ip) => vec![std::net::SocketAddr::new(ip.into(), port)],
            url::Host::Domain(host) => tokio::net::lookup_host((host, port))
                .await?
                .take(64)
                .collect(),
        };
        Ok(addresses
            .into_iter()
            .filter(|a| policy::public_ip(a.ip()))
            .take(8)
            .collect())
    }
    async fn open(&self, raw: &str) -> Result<Socket> {
        let normalized = policy::relay_url(raw)?;
        let url = url::Url::parse(&normalized)?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_SIGNAL))
            .max_frame_size(Some(MAX_SIGNAL));
        tokio::time::timeout(IO_TIMEOUT, async {
            #[cfg(test)]
            if let Some(fixture) = &self.fixture {
                let address = fixture
                    .addresses
                    .get(&normalized)
                    .context("unknown isolated relay")?;
                let tcp = TcpStream::connect(address).await?;
                tcp.set_nodelay(true)?;
                return Ok(client_async_tls_with_config(
                    normalized.as_str(),
                    tcp,
                    Some(config),
                    Some(fixture.connector.clone()),
                )
                .await?
                .0);
            }
            // Resolve once, reject private/special addresses, then connect to
            // that exact public IP. TLS still validates the original hostname.
            let resolving = Instant::now();
            let addresses = Self::addresses(&url).await?;
            let dns_ms = resolving.elapsed().as_millis();
            let connecting = Instant::now();
            let mut last = None;
            for address in addresses {
                match TcpStream::connect(address).await {
                    Ok(tcp) => {
                        tcp.set_nodelay(true)?;
                        let tcp_ms = connecting.elapsed().as_millis();
                        let upgrading = Instant::now();
                        let (socket, _) = client_async_tls_with_config(
                            normalized.as_str(),
                            tcp,
                            Some(config),
                            None,
                        )
                        .await?
                        ;
                        log::info!(target:crate::diagnostics::TARGET,"relay_socket_open dns_ms={dns_ms} tcp_ms={tcp_ms} tls_websocket_ms={} tcp_nodelay=true",upgrading.elapsed().as_millis());
                        return Ok(socket);
                    }
                    Err(error) => last = Some(error),
                }
            }
            Err(last
                .map(anyhow::Error::from)
                .unwrap_or_else(|| anyhow!("relay has no permitted public address")))
        })
        .await?
    }
}

async fn frame(socket: &mut Socket) -> Result<Message> {
    loop {
        let message = socket.next().await.context("relay stream ended")??;
        // Control-plane fairness even if an untrusted relay floods ready data.
        tokio::task::yield_now().await;
        match message {
            Message::Ping(bytes) => socket.send(Message::Pong(bytes)).await?,
            Message::Close(_) => bail!("relay closed connection"),
            other => return Ok(other),
        }
    }
}
fn parts(message: Message) -> Option<Vec<Value>> {
    let Message::Text(text) = message else {
        return None;
    };
    serde_json::from_str::<Value>(&text)
        .ok()?
        .as_array()
        .cloned()
}

async fn publish(network: &Network, url: &str, event: &Event) -> Result<()> {
    publish_connected(network, url, event, None).await.map(drop)
}
async fn publish_connected(
    network: &Network,
    url: &str,
    event: &Event,
    reused: Option<Socket>,
) -> Result<Socket> {
    tokio::time::timeout(IO_TIMEOUT, async {
        if let Some(mut socket) = reused {
            match acknowledge(&mut socket, event, url).await {
                Ok(true) => return Ok(socket),
                Ok(false) => bail!("relay rejected event publication"),
                Err(e) if e.is::<Limited>() => return Err(e),
                Err(_) => {}
            }
        }
        let mut socket = network.open(url).await?;
        ensure!(
            acknowledge(&mut socket, event, url).await?,
            "relay rejected event publication"
        );
        Ok(socket)
    })
    .await?
}
async fn acknowledge(socket: &mut Socket, event: &Event, url: &str) -> Result<bool> {
    socket
        .send(Message::Text(json!(["EVENT", event]).to_string().into()))
        .await?;
    let id = event.id.to_hex();
    loop {
        let Some(message) = parts(frame(socket).await?) else {
            continue;
        };
        if message.len() >= 4 && message[0] == "OK" && message[1] == id {
            if rate_limited(&message) {
                return Err(Limited(url.to_owned()).into());
            }
            return Ok(message[2] == true);
        }
        // An optional AUTH challenge is not proof authentication is needed.
    }
}

async fn peer_list(network: &Network, url: &str, peer: PublicKey) -> Result<Option<Event>> {
    tokio::time::timeout(IO_TIMEOUT, async {
        let mut socket=network.open(url).await?;
        socket.send(Message::Text(json!(["REQ","evoparseq-relays",{"kinds":[10002],"authors":[peer.to_hex()],"limit":1}]).to_string().into())).await?;
        let mut latest: Option<Event>=None;
        let mut examined=0;
        loop {
            let Some(message)=parts(frame(&mut socket).await?) else {continue};
            if message.len()>=2 && message[1]=="evoparseq-relays" {
                if message[0]=="EOSE" {return Ok(latest)}
                ensure!(message[0]!="CLOSED","relay-list subscription rejected");
                if message.len()==3 && message[0]=="EVENT" {
                    examined+=1;ensure!(examined<=64,"relay-list response exceeds limit");
                    if let Ok(event)=serde_json::from_value::<Event>(message[2].clone()) {
                        if policy::inbox_list(&event,peer,unix_seconds()?).is_ok() && newer_event(&event,latest.as_ref()) {latest=Some(event);}
                    }
                }
            }
        }
    }).await?
}
fn newer_event(event: &Event, previous: Option<&Event>) -> bool {
    previous.is_none_or(|old| {
        event.created_at > old.created_at
            || (event.created_at == old.created_at && event.id < old.id)
    })
}

async fn catalogue(network: &Network, url: &str) -> Result<Vec<String>> {
    tokio::time::timeout(IO_TIMEOUT, async {
        let mut socket = network.open(url).await?;
        socket
            .send(Message::Text(
                json!(["REQ","evoparseq-catalogue",{"kinds":[30166],"limit":128}])
                    .to_string()
                    .into(),
            ))
            .await?;
        let now = unix_seconds()?;
        let mut urls = Vec::new();
        let mut examined = 0;
        loop {
            let Some(message) = parts(frame(&mut socket).await?) else {
                continue;
            };
            if message.len() >= 2 && message[1] == "evoparseq-catalogue" {
                if message[0] == "EOSE" {
                    return Ok(urls);
                }
                ensure!(message[0] != "CLOSED", "catalogue subscription rejected");
                if message.len() == 3 && message[0] == "EVENT" {
                    examined += 1;
                    ensure!(examined <= 256, "catalogue response exceeds limit");
                    if let Ok(event) = serde_json::from_value::<Event>(message[2].clone()) {
                        if let Ok(url) = policy::monitor_candidate(&event, now) {
                            if !urls.contains(&url) {
                                urls.push(url);
                            }
                        }
                    }
                    if urls.len() >= MAX_CANDIDATES {
                        return Ok(urls);
                    }
                }
            }
        }
    })
    .await?
}

async fn probe(network: &Network, url: &str) -> Result<u64> {
    Ok(probe_connected(network, url, 3).await?.0)
}
async fn probe_connected(
    network: &Network,
    url: &str,
    sample_count: usize,
) -> Result<(u64, Socket)> {
    tokio::time::timeout(IO_TIMEOUT, async {
        let mut socket=network.open(url).await?;
        let mut samples=vec![0u64;sample_count];
        for sample in &mut samples {
            let nonce=session_id()?.into_bytes();let start=Instant::now();
            socket.send(Message::Ping(nonce.clone().into())).await?;
            loop {if matches!(frame(&mut socket).await?,Message::Pong(bytes) if bytes.as_ref()==nonce.as_slice()){break}}
            *sample=start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        }
        // A random self-addressed synthetic gift wrap proves anonymous read,
        // write and round trip. It contains no production identity or session.
        let keys=Keys::generate();let signal=Signal::new(session_id()?,Body::Reject)?;
        let event=seal(&keys,keys.public_key(),&signal)?;let id=event.id.to_hex();
        socket.send(Message::Text(json!(["REQ","evoparseq-probe",{"kinds":[1059],"#p":[keys.public_key().to_hex()],"limit":0}]).to_string().into())).await?;
        socket.send(Message::Text(json!(["EVENT",event]).to_string().into())).await?;
        let (mut accepted,mut read_back)=(false,false);
        loop {
            let Some(message)=parts(frame(&mut socket).await?) else {continue};
            if message.len()>=4 && message[0]=="OK" && message[1]==id {ensure!(message[2]==true,"probe publication rejected");accepted=true;}
            if message.len()>=2 && message[0]=="CLOSED" && message[1]=="evoparseq-probe" {bail!("probe subscription rejected");}
            if message.len()==3 && message[0]=="EVENT" && message[1]=="evoparseq-probe" {
                if let Ok(observed)=serde_json::from_value::<Event>(message[2].clone()) {read_back=observed==event;}
            }
            if accepted && read_back {
                socket.send(Message::Text(json!(["CLOSE","evoparseq-probe"]).to_string().into())).await?;
                samples.sort_unstable();return Ok((samples[sample_count/2],socket))
            }
        }
    }).await?
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cache {
    version: u8,
    candidates: Vec<String>,
    peer: Option<Event>,
    published_at: u64,
}
impl Cache {
    async fn read(path: &Path, peer: PublicKey) -> Self {
        let result = async {
            let mut bytes = Vec::new();
            tokio::fs::File::open(path)
                .await?
                .take(CACHE_LIMIT as u64 + 1)
                .read_to_end(&mut bytes)
                .await?;
            ensure!(bytes.len() <= CACHE_LIMIT, "relay cache too large");
            let mut cache: Self = serde_json::from_slice(&bytes)?;
            ensure!(
                cache.version == 1 && cache.candidates.len() <= MAX_CANDIDATES,
                "unsupported relay cache"
            );
            ensure!(
                cache.published_at <= unix_seconds()?.saturating_add(300),
                "invalid relay cache clock"
            );
            cache.candidates = cache
                .candidates
                .iter()
                .filter_map(|url| policy::relay_url(url).ok())
                .collect();
            if cache.peer.as_ref().is_some_and(|event| {
                policy::inbox_list(event, peer, unix_seconds().unwrap_or(0)).is_err()
            }) {
                cache.peer = None;
            }
            Ok::<_, anyhow::Error>(cache)
        }
        .await;
        result.unwrap_or_default()
    }
    async fn write(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self)?;
        ensure!(bytes.len() <= CACHE_LIMIT, "relay cache exceeds limit");
        let mut temporary = path.as_os_str().to_os_string();
        temporary.push(format!(".{}.tmp", session_id()?));
        let temporary = PathBuf::from(temporary);
        let result = async {
            let mut file = tokio::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)
                .await?;
            file.write_all(&bytes).await?;
            file.flush().await?;
            drop(file);
            tokio::fs::rename(&temporary, path).await?;
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&temporary).await;
        }
        result
    }
}

// Keep the reactor alive after handoff: the replacement sockets stay
// registered on it. Dropping the owner closes the stop sender without
// joining a thread or shutting down a runtime on the media executor.
struct RefreshExecutor {
    handle: tokio::runtime::Handle,
    _stop: tokio::sync::oneshot::Sender<()>,
}
impl RefreshExecutor {
    async fn start() -> Option<Self> {
        let (ready, handle) = tokio::sync::oneshot::channel();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("nostr-refresh".into())
            .spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    if ready.send(runtime.handle().clone()).is_ok() {
                        let _ = runtime.block_on(stopped);
                    }
                }
            })
            .ok()?;
        Some(Self {
            handle: handle.await.ok()?,
            _stop: stop,
        })
    }
}

pub(crate) struct AutoMailbox {
    mailbox: Mailbox,
    socket_owner: tokio::runtime::Handle,
    urls: Vec<String>,
    anchors: Vec<String>,
    feeds: Vec<String>,
    network: Network,
    cache: Cache,
    cache_path: PathBuf,
    // None means startup's single sample is eligible but still needs the
    // background three-sample measurement; never subtract from clock origin.
    healthy: BTreeMap<String, (u64, Option<Instant>)>,
    cooldown: BTreeMap<String, Instant>,
    next_tick: Instant,
    next_catalogue: Instant,
    advertised: Vec<String>,
    write_pause: BTreeMap<String, Instant>,
    startup_probes: JoinSet<StartupResult>,
    publications: JoinSet<Publication>,
    outbound: Option<(String, Socket, Instant)>,
    pending: VecDeque<Box<Signal>>,
    refreshes: JoinSet<Result<Option<Box<AutoMailbox>>>>,
    // Owned by the live inbox, never by its snapshots. Declared after both
    // mailbox and refreshes so replacement sockets and the join set drop
    // before shutdown is signalled. Never reset on handoff or peer changes.
    executor: Option<RefreshExecutor>,
    persist: bool,
    // Discovery policy only: sockets remain owned by the live receiver.
    retained_urls: Vec<String>,
    // Only a verified list received during this process enables reuse. A disk
    // cache alone does not establish a live signed-list subscription result.
    peer_observed: bool,
}

impl AutoMailbox {
    async fn connect(protection: Arc<super::Protection>, path: &Path) -> Result<Self> {
        let mut mailbox = Mailbox::empty(
            protection.identity.keys.clone(),
            protection.peer.nostr,
            true,
        );
        mailbox.protection = Some(protection);
        Self::start_mailbox(
            mailbox,
            path,
            Network::default(),
            BOOTSTRAPS.iter().map(|s| s.to_string()).collect(),
            CATALOGUES.iter().map(|s| s.to_string()).collect(),
        )
        .await
    }
    #[cfg(test)]
    async fn start(
        keys: Keys,
        peer: PublicKey,
        path: &Path,
        network: Network,
        anchors: Vec<String>,
        feeds: Vec<String>,
    ) -> Result<Self> {
        Self::start_mailbox(
            Mailbox::empty(keys, peer, true),
            path,
            network,
            anchors,
            feeds,
        )
        .await
    }
    async fn start_mailbox(
        mailbox: Mailbox,
        path: &Path,
        network: Network,
        anchors: Vec<String>,
        feeds: Vec<String>,
    ) -> Result<Self> {
        let peer = mailbox.peer;
        let now = Instant::now();
        let mut this = Self {
            mailbox,
            socket_owner: tokio::runtime::Handle::current(),
            urls: Vec::new(),
            anchors,
            feeds,
            network,
            cache: Cache::read(path, peer).await,
            cache_path: path.into(),
            healthy: BTreeMap::new(),
            cooldown: BTreeMap::new(),
            write_pause: BTreeMap::new(),
            next_tick: now,
            next_catalogue: now,
            advertised: Vec::new(),
            startup_probes: JoinSet::new(),
            publications: JoinSet::new(),
            outbound: None,
            pending: VecDeque::new(),
            refreshes: JoinSet::new(),
            executor: None,
            persist: true,
            retained_urls: Vec::new(),
            peer_observed: false,
        };
        this.mailbox.instance = Some(session_id()?);
        // One deadline for the entire cold start, including catalogue fallback.
        // Start on the first verified socket. Additional probes overlap the
        // advertisement and peer lookup without a collection timeout.
        tokio::time::timeout(IO_TIMEOUT, this.initialize())
            .await
            .context("automatic relay startup deadline elapsed")??;
        this.next_tick = Instant::now() + HEALTH_INTERVAL;
        Ok(this)
    }
    async fn initialize(&mut self) -> Result<()> {
        // Reserve slots for newly discovered candidates even if every cached
        // socket is slow. Tasks are scoped to this start; no media thread/timer.
        const PROBES: usize = TARGET + BOOTSTRAPS.len() + 4;
        let mut tasks = JoinSet::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut pending = VecDeque::new();
        let mut probing = 0usize;
        for url in self
            .anchors
            .iter()
            .chain(self.cache.candidates.iter().take(TARGET))
        {
            if seen.insert(url.clone()) {
                pending.push_back(url.clone());
            }
        }
        for feed in &self.feeds {
            let feed = feed.clone();
            let network = self.network.clone();
            tasks.spawn(async move {
                // A short startup-only hedge avoids catalogue I/O on the usual
                // fast path, without serializing discovery behind failed probes.
                tokio::time::sleep(Duration::from_millis(250)).await;
                StartupResult::Catalogue(catalogue(&network, &feed).await)
            });
        }
        loop {
            while probing < PROBES {
                let Some(url) = pending.pop_front() else {
                    break;
                };
                let network = self.network.clone();
                probing += 1;
                tasks.spawn(async move {
                    let result = probe_connected(&network, &url, 1).await;
                    StartupResult::Probe(url, result.map(|(rtt, socket)| (rtt, Box::new(socket))))
                });
            }
            let Some(result) = tasks.join_next().await else {
                bail!("no public anonymous Nostr inbox is reachable")
            };
            match result {
                Ok(StartupResult::Probe(url, Ok((rtt, socket)))) => {
                    if !self.mailbox.attach(0, *socket).await {
                        probing -= 1;
                        continue;
                    }
                    self.healthy.insert(url.clone(), (rtt, None));
                    self.cooldown.remove(&url);
                    self.startup_probes = tasks;
                    self.urls.push(url);
                    self.add_ready_inboxes();
                    let actual = self.active_urls();
                    self.advertise(&actual).await?;
                    log::info!(target:crate::diagnostics::TARGET,"automatic_inbox_relays={} target={TARGET}",actual.len());
                    return Ok(());
                }
                Ok(StartupResult::Probe(url, Err(_))) => {
                    probing -= 1;
                    self.cooldown
                        .insert(url, Instant::now() + Duration::from_secs(60));
                }
                Ok(StartupResult::Catalogue(Ok(urls))) => {
                    for url in urls {
                        if seen.len() >= MAX_CANDIDATES + self.anchors.len() {
                            break;
                        }
                        if seen.insert(url.clone()) {
                            pending.push_back(url.clone());
                            if !self.anchors.contains(&url) && !self.cache.candidates.contains(&url)
                            {
                                self.cache.candidates.insert(0, url);
                                self.cache.candidates.truncate(MAX_CANDIDATES);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // Do not wait for a slow standby or publish an address before both
    // subscription writes succeed. Pending writes drop with the unused socket.
    fn add_ready_inboxes(&mut self) {
        while self.urls.len() < TARGET {
            let Some(result) = self.startup_probes.try_join_next() else {
                break;
            };
            let Ok(StartupResult::Probe(url, Ok((rtt, socket)))) = result else {
                continue;
            };
            if self.urls.contains(&url) {
                continue;
            }
            if self.mailbox.attach(self.urls.len(), *socket).now_or_never() == Some(true) {
                self.cooldown.remove(&url);
                self.healthy.insert(url.clone(), (rtt, None));
                self.urls.push(url);
            }
        }
        if self.urls.len() >= TARGET {
            self.startup_probes = JoinSet::new();
        }
    }
    fn with_reply_inbox(&mut self, mut signal: Signal) -> Result<Signal> {
        self.add_ready_inboxes();
        let urls = self.active_urls();
        if urls.len() > 1 {
            let stamp = unix_seconds()?.max(self.cache.published_at.saturating_add(1));
            let instance = self
                .mailbox
                .instance
                .as_deref()
                .context("missing local instance")?;
            signal.reply_inbox = Some(Box::new(policy::announce_instance(
                &self.mailbox.keys,
                &urls,
                stamp,
                instance,
            )?));
        }
        log::info!(target:crate::diagnostics::TARGET,"reply_inbox_count={} target={TARGET}",urls.len());
        Ok(signal)
    }
    fn observe_reply_inbox(&mut self, signal: &Signal) {
        if !matches!(signal.body, Body::Connect { .. } | Body::Discover) {
            return;
        }
        let Some(event) = signal.reply_inbox.as_deref() else {
            return;
        };
        let peer = self.mailbox.peer;
        let old = self.cache.peer.as_ref().filter(|e| e.pubkey == peer);
        if newer_event(event, old)
            && policy::inbox_list(event, peer, unix_seconds().unwrap_or_default())
                .is_ok_and(|urls| !urls.is_empty())
        {
            self.cache.peer = Some(event.clone());
            self.peer_observed = true;
        }
    }
    async fn measure(&mut self, urls: Vec<String>) {
        let now = Instant::now();
        let mut unique = std::collections::BTreeSet::new();
        let urls: Vec<_> = urls
            .into_iter()
            .filter(|url| {
                unique.insert(url.clone())
                    && self.cooldown.get(url).is_none_or(|until| *until <= now)
            })
            .take(MAX_CANDIDATES)
            .collect();
        let network = self.network.clone();
        let results: Vec<_> = stream::iter(urls.into_iter().map(|url| {
            let network = network.clone();
            async move {
                let result = probe(&network, &url).await;
                (url, result)
            }
        }))
        .buffer_unordered(4)
        .collect()
        .await;
        for (url, result) in results {
            match result {
                Ok(rtt) => {
                    self.healthy
                        .insert(url.clone(), (rtt, Some(Instant::now())));
                    self.cooldown.remove(&url);
                }
                Err(_) => {
                    self.healthy.remove(&url);
                    self.cooldown
                        .insert(url, Instant::now() + Duration::from_secs(60));
                }
            }
        }
    }
    async fn discover(&mut self) {
        let network = self.network.clone();
        let results: Vec<_> = stream::iter(self.feeds.clone().into_iter().map(|url| {
            let network = network.clone();
            async move { catalogue(&network, &url).await }
        }))
        .buffer_unordered(3)
        .collect()
        .await;
        let previous = std::mem::take(&mut self.cache.candidates);
        self.cache.candidates = self
            .active_urls()
            .into_iter()
            .chain(self.retained_urls.iter().cloned())
            .filter(|url| !self.anchors.contains(url))
            .collect();
        self.cache.candidates.sort();
        self.cache.candidates.dedup();
        for urls in results
            .into_iter()
            .flatten()
            .chain(std::iter::once(previous))
        {
            for url in urls {
                if self.cache.candidates.len() < MAX_CANDIDATES.saturating_sub(self.anchors.len())
                    && !self.cache.candidates.contains(&url)
                {
                    self.cache.candidates.push(url);
                }
            }
        }
        // Retain the active inbox, explore fresh reports ahead of old standby
        // URLs, and bound health/cooldown state across catalogue churn.
        self.healthy
            .retain(|url, _| self.anchors.contains(url) || self.cache.candidates.contains(url));
        self.cooldown
            .retain(|url, _| self.anchors.contains(url) || self.cache.candidates.contains(url));
        self.next_catalogue = Instant::now() + Duration::from_secs(900);
    }
    fn active_urls(&self) -> Vec<String> {
        self.mailbox
            .relay_indices
            .iter()
            .zip(&self.mailbox.live)
            .filter(|(_, live)| **live)
            .map(|(index, _)| self.urls[*index].clone())
            .collect()
    }
    async fn save(&mut self) {
        self.cache.version = 1;
        if !self.persist {
            return;
        }
        if self.cache.write(&self.cache_path).await.is_err() {
            log::warn!(target:crate::diagnostics::TARGET,"relay_cache_write=failed");
        }
    }
    async fn advertise(&mut self, urls: &[String]) -> Result<()> {
        let now = unix_seconds()?;
        let stamp = now.max(self.cache.published_at.saturating_add(1));
        ensure!(
            stamp <= now.saturating_add(300),
            "relay advertisement clock exceeds permitted skew"
        );
        let instance = self
            .mailbox
            .instance
            .as_deref()
            .context("missing local instance")?;
        let event = policy::announce_instance(&self.mailbox.keys, urls, stamp, instance)?;
        let mut destinations = self.anchors.clone();
        for url in urls {
            if !destinations.contains(url) {
                destinations.push(url.clone());
            }
        }
        self.collect_publications();
        self.filter_writes(&mut destinations);
        let destinations = destinations
            .into_iter()
            .map(|url| {
                let eligible = self.anchors.contains(&url);
                (url, eligible)
            })
            .collect();
        let start = Instant::now();
        let published = self.publish_event(destinations, event).await;
        log::info!(target:crate::diagnostics::TARGET,"relay_list_publish elapsed_us={} accepted={}",start.elapsed().as_micros(),published.is_ok());
        published.context("no public bootstrap accepted the signed inbox list")?;
        self.cache.published_at = stamp;
        self.advertised = urls.to_vec();
        self.save().await;
        Ok(())
    }
    // Never rebuild the same set of healthy subscriptions during play
    // just because two probe RTTs traded places. Actual membership changes
    // and hourly signed announcements still use make-before-break.
    fn keep_pool(&self, selected: &[String], now: u64) -> bool {
        !self.persist
            && self.mailbox.sinks.is_empty()
            && now.saturating_sub(self.cache.published_at) < 3600
            && self.retained_urls == self.advertised
            && (selected == self.retained_urls
                || (self.mailbox.locked_peer.is_some()
                    && selected.len() == self.retained_urls.len()
                    && selected.iter().all(|url| self.retained_urls.contains(url))))
    }
    async fn replace(&mut self) -> Result<()> {
        self.replace_with(BTreeMap::new()).await
    }
    async fn replace_with(&mut self, mut ready: BTreeMap<String, Socket>) -> Result<()> {
        let ranked: Vec<_> = self
            .healthy
            .iter()
            .map(|(url, (rtt, _))| (url.clone(), *rtt))
            .collect();
        let selected = policy::ranked_pool(&ranked, &self.anchors);
        ensure!(
            !selected.is_empty(),
            "no public anonymous Nostr inbox is reachable"
        );
        // A policy-only worker must not pretend to own the live sockets. Keep
        // those sockets when membership and the signed advertisement are current.
        if self.keep_pool(&selected, unix_seconds()?) {
            return Ok(());
        }
        if selected == self.active_urls() {
            if selected != self.advertised
                || unix_seconds()?.saturating_sub(self.cache.published_at) >= 3600
            {
                self.advertise(&selected).await?;
            }
            return Ok(());
        }
        let mut next = Mailbox::empty(self.mailbox.keys.clone(), self.mailbox.peer, true);
        next.protection = self.mailbox.protection.clone();
        next.allowed = self.mailbox.allowed.clone();
        next.locked_peer = self.mailbox.locked_peer;
        next.presence = self.mailbox.presence.clone();
        next.observer = self.mailbox.observer.clone();
        next.instance = self.mailbox.instance.clone();
        let network = &self.network;
        let inputs: Vec<_> = selected
            .iter()
            .enumerate()
            .map(|(index, url)| (index, url.clone(), ready.remove(url)))
            .collect();
        let active_refresh =
            !self.persist && self.mailbox.locked_peer.is_some() && !self.retained_urls.is_empty();
        let opening = Instant::now();
        let sockets: Vec<_> =
            stream::iter(inputs.into_iter().map(|(index, url, socket)| async move {
                (
                    index,
                    match socket {
                        Some(socket) => Ok(socket),
                        None => network.open(&url).await,
                    },
                )
            }))
            .buffer_unordered(if active_refresh { 2 } else { 4 })
            .collect()
            .await;
        let subscribing = Instant::now();
        let mut sockets = sockets;
        sockets.sort_by_key(|(index, _)| *index);
        for (index, result) in sockets {
            if active_refresh {
                tokio::task::yield_now().await;
            }
            let attached = match result {
                Ok(socket) => next.attach(index, socket).await,
                Err(_) => false,
            };
            if !attached {
                self.healthy.remove(&selected[index]);
                self.cooldown.insert(
                    selected[index].clone(),
                    Instant::now() + Duration::from_secs(60),
                );
            }
        }
        log::info!(target:crate::diagnostics::TARGET,"relay_subscriptions open_us={} subscribe_us={} attached={}",subscribing.duration_since(opening).as_micros(),subscribing.elapsed().as_micros(),next.sinks.len());
        ensure!(
            !next.sinks.is_empty(),
            "no public inbox subscription could be opened"
        );
        let actual: Vec<_> = next
            .relay_indices
            .iter()
            .map(|index| selected[*index].clone())
            .collect();
        // New subscriptions exist before discovery moves. On publication
        // failure the old subscriptions and replay guard remain intact.
        if self.mailbox.sinks.is_empty() {
            self.mailbox = next;
            self.urls = selected;
            self.advertise(&actual).await?;
            log::info!(target:crate::diagnostics::TARGET,"automatic_inbox_relays={} target={TARGET}",actual.len());
            return Ok(());
        }
        self.advertise(&actual).await?;
        next.seen = std::mem::take(&mut self.mailbox.seen);
        self.mailbox = next;
        self.urls = selected;
        log::info!(target:crate::diagnostics::TARGET,"automatic_inbox_relays={} target={TARGET}",actual.len());
        Ok(())
    }
    fn expire_relays(&mut self, now: Instant) {
        for index in 0..self.mailbox.sinks.len() {
            if self.mailbox.pings[index]
                .as_ref()
                .is_some_and(|(_, sent)| now.duration_since(*sent) >= HEALTH_INTERVAL)
            {
                self.mailbox.live[index] = false;
            }
            if !self.mailbox.live[index] {
                let url = &self.urls[self.mailbox.relay_indices[index]];
                self.healthy.remove(url);
                self.cooldown
                    .entry(url.clone())
                    .or_insert(now + Duration::from_secs(60));
            }
        }
    }
    async fn tick(&mut self) -> Result<()> {
        self.collect_publications();
        let now = Instant::now();
        self.expire_relays(now);
        let catalogue = now >= self.next_catalogue;
        if catalogue {
            self.discover().await;
        }
        let measuring = Instant::now();
        let mut candidates = self.anchors.clone();
        candidates.extend(self.cache.candidates.iter().cloned());
        candidates.retain(|url| {
            self.cooldown.get(url).is_none_or(|until| *until <= now)
                && self.healthy.get(url).is_none_or(|(_, measured)| {
                    measured
                        .is_none_or(|stamp| now.duration_since(stamp) >= Duration::from_secs(900))
                })
        });
        // Bounded work per maintenance round, including after a long pause.
        self.measure(candidates.into_iter().take(4).collect()).await;
        let replacing = Instant::now();
        let replacement = self.replace().await;
        log::info!(target:crate::diagnostics::TARGET,"relay_refresh_stages catalogue={catalogue} catalogue_us={} probes_us={} replacement_us={}",measuring.duration_since(now).as_micros(),replacing.duration_since(measuring).as_micros(),replacing.elapsed().as_micros());
        // Ping after slow discovery work; the receive loop drains Pong replies
        // before the next deadline, rather than charging probe time to peers.
        self.ping_live().await?;
        self.next_tick = Instant::now() + HEALTH_INTERVAL;
        replacement
    }
    async fn ping_live(&mut self) -> Result<()> {
        self.mailbox.rejected.flush();
        let nonces = self
            .mailbox
            .live
            .iter()
            .zip(&self.mailbox.pings)
            .map(|(live, ping)| {
                if *live && ping.is_none() {
                    session_id().map(|id| Some(id.into_bytes()))
                } else {
                    Ok(None)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        // Bound total heartbeat write time to one second, rather than one
        // second per relay. This is separate from catalogue/probe work.
        let mut sends = Vec::new();
        for (index, (sink, nonce)) in self.mailbox.sinks.iter_mut().zip(nonces).enumerate() {
            if let Some(nonce) = nonce {
                sends.push(async move {
                    let result = tokio::time::timeout(
                        Duration::from_secs(1),
                        sink.send(Message::Ping(nonce.clone().into())),
                    )
                    .await;
                    (index, nonce, matches!(result, Ok(Ok(()))))
                });
            }
        }
        let results: Vec<_> = stream::iter(sends).buffer_unordered(TARGET).collect().await;
        for (index, nonce, sent) in results {
            if sent {
                self.mailbox.pings[index] = Some((nonce, Instant::now()));
            } else {
                self.mailbox.live[index] = false;
            }
        }
        Ok(())
    }
    async fn recipient(&mut self) -> Result<Vec<String>> {
        let peer = self.mailbox.peer;
        let query = format!("evoparseq-list-{}", session_id()?);
        let mut waiting = std::collections::BTreeSet::new();
        let mut lookups = JoinSet::new();
        let has_anchor = self
            .mailbox
            .relay_indices
            .iter()
            .enumerate()
            .any(|(slot, index)| {
                self.mailbox.live[slot] && self.anchors.contains(&self.urls[*index])
            });
        for url in &self.anchors {
            let slot = self
                .mailbox
                .relay_indices
                .iter()
                .enumerate()
                .find(|(slot, index)| self.mailbox.live[*slot] && self.urls[**index] == *url)
                .map(|(slot, _)| slot);
            let request = Message::Text(
                json!(["REQ",query,{"kinds":[10002],"authors":[peer.to_hex()],"limit":1}])
                    .to_string()
                    .into(),
            );
            if let Some(slot) = slot {
                if matches!(
                    tokio::time::timeout(IO_TIMEOUT, self.mailbox.sinks[slot].send(request)).await,
                    Ok(Ok(()))
                ) {
                    waiting.insert(slot);
                    continue;
                }
                self.mailbox.live[slot] = false;
            }
            // A healthy established bootstrap supplies current signed metadata.
            // Do not reopen absent/slow anchors on every signaling message.
            if has_anchor {
                continue;
            }
            let network = self.network.clone();
            let url = url.clone();
            lookups.spawn(async move { peer_list(&network, &url, peer).await });
        }
        let mut latest = self.cache.peer.clone();
        let mut examined = 0;
        let deadline = tokio::time::Instant::now() + IO_TIMEOUT;
        while !waiting.is_empty() || !lookups.is_empty() {
            tokio::select! {
                item=self.mailbox.receive_item(None,None,Some(&query)),if !waiting.is_empty()=>match item {
                    Ok(Received::RelayControl(_,parts)) if parts.get(1).is_some_and(|id| id==PEER_LIST_SUBSCRIPTION)=>{
                        self.observe_control(&parts);
                        if let Some(event)=&self.cache.peer {if newer_event(event,latest.as_ref()){latest=Some(event.clone());}}
                    },
                    Ok(Received::RelayControl(index,parts)) if waiting.contains(&index)=>{
                        if parts[0]=="EOSE" || parts[0]=="CLOSED" {waiting.remove(&index);}
                        else if parts.len()==3 && parts[0]=="EVENT" {
                            examined+=1;if examined>64*self.anchors.len(){break;}
                            if let Ok(event)=serde_json::from_value::<Event>(parts[2].clone()) {
                                if policy::inbox_list(&event,peer,unix_seconds()?).is_ok() {self.peer_observed=true;if newer_event(&event,latest.as_ref()){latest=Some(event);}}
                            }
                        }
                    },
                    Ok(Received::Signal(signal))=>self.buffer_signal(signal),
                    Err(_)=>{waiting.clear();},
                    _=>{},
                },
                result=lookups.join_next(),if !lookups.is_empty()=>{if let Some(Ok(Ok(Some(event))))=result {self.peer_observed=true;if newer_event(&event,latest.as_ref()){latest=Some(event);}break;}},
                _=tokio::time::sleep_until(deadline)=>break,
            }
        }
        // Close only this query's subscription; retain the authenticated inbox.
        let close = Message::Text(json!(["CLOSE", query]).to_string().into());
        for (slot, index) in self.mailbox.relay_indices.iter().enumerate() {
            if self.mailbox.live[slot]
                && self.anchors.contains(&self.urls[*index])
                && !matches!(
                    tokio::time::timeout(
                        Duration::from_secs(1),
                        self.mailbox.sinks[slot].send(close.clone())
                    )
                    .await,
                    Ok(Ok(()))
                )
            {
                self.mailbox.live[slot] = false;
            }
        }
        self.cache.peer = latest;
        self.save().await;
        let event = self
            .cache
            .peer
            .as_ref()
            .context("paired public key has no discoverable signed NIP-65 inbox list")?;
        let urls = policy::inbox_list(event, peer, unix_seconds()?)?;
        ensure!(
            !urls.is_empty(),
            "paired public key revoked its public inbox list"
        );
        Ok(urls)
    }
    fn observe_control(&mut self, parts: &[Value]) {
        if parts.len() != 3 || parts[0] != "EVENT" || parts[1] != PEER_LIST_SUBSCRIPTION {
            return;
        }
        let Ok(event) = serde_json::from_value::<Event>(parts[2].clone()) else {
            return;
        };
        if policy::inbox_list(&event, self.mailbox.peer, unix_seconds().unwrap_or(0)).is_ok() {
            self.peer_observed = true;
            if newer_event(&event, self.cache.peer.as_ref()) {
                self.cache.peer = Some(event);
            }
        }
    }
    fn drain_ready(&mut self) {
        // Process already readable updates before choosing destinations, without
        // adding a timer or waiting for unrelated/slow relays. Preserve signals.
        for _ in 0..64 {
            if self.pending.len() >= 8 {
                break;
            }
            match self.mailbox.receive_item(None, None, None).now_or_never() {
                Some(Ok(Received::RelayControl(_, parts))) => self.observe_control(&parts),
                Some(Ok(Received::Signal(signal))) => self.buffer_signal(signal),
                _ => break,
            }
        }
    }
    async fn destinations(&mut self) -> Result<Vec<String>> {
        self.drain_ready();
        if self
            .cache
            .peer
            .as_ref()
            .is_some_and(|event| event.pubkey != self.mailbox.peer)
        {
            self.cache.peer = None;
            self.peer_observed = false;
        }
        if self.peer_observed
            && self
                .mailbox
                .relay_indices
                .iter()
                .enumerate()
                .any(|(slot, index)| {
                    self.mailbox.live[slot]
                        && self.mailbox.peer_subscriptions[slot]
                        && self.anchors.contains(&self.urls[*index])
                })
        {
            if let Some(event) = &self.cache.peer {
                let urls = policy::inbox_list(event, self.mailbox.peer, unix_seconds()?)?;
                ensure!(
                    !urls.is_empty(),
                    "paired public key revoked its public inbox list"
                );
                log::info!(target:crate::diagnostics::TARGET,"peer_list_source=observed_cache");
                return Ok(urls);
            }
        }
        let started = Instant::now();
        let result = self.recipient().await;
        log::info!(target:crate::diagnostics::TARGET,"peer_list_source=query elapsed_ms={} success={}",started.elapsed().as_millis(),result.is_ok());
        result
    }
    fn queue_discovery(&mut self, id: &str) -> Result<()> {
        let probe = self.with_reply_inbox(Signal::new(id.into(), Body::Discover)?)?;
        self.queue_peer(&probe)
    }
    fn queue_peer(&mut self, signal: &Signal) -> Result<()> {
        let event = self
            .cache
            .peer
            .as_ref()
            .context("missing signed peer metadata")?;
        let urls = policy::inbox_list(event, self.mailbox.peer, unix_seconds()?)?;
        ensure!(
            !urls.is_empty(),
            "paired public key revoked its public inbox list"
        );
        self.queue_signal(urls, signal)
    }
    fn queue_signal(&mut self, mut urls: Vec<String>, signal: &Signal) -> Result<()> {
        self.collect_publications();
        self.filter_writes(&mut urls);
        if urls.is_empty() || self.publications.len() + urls.len() > MAX_PUBLICATIONS {
            log::warn!(target:crate::diagnostics::TARGET,"discovery_probe=deferred reason=publication_budget");
            return Ok(());
        }
        let event = Arc::new(self.mailbox.seal_signal(signal)?);
        for url in urls {
            let network = self.network.clone();
            let event = Arc::clone(&event);
            self.publications.spawn(async move {
                let result = publish(&network, &url, &event).await;
                (event.id, true, result.map(|()| None))
            });
        }
        Ok(())
    }
    async fn send(&mut self, signal: &Signal) -> Result<()> {
        let destinations = self.destinations().await?;
        self.send_to(destinations, signal).await
    }
    fn pause_writes(&mut self, url: String) {
        let now = Instant::now();
        self.write_pause.retain(|_, until| *until > now);
        if self.write_pause.len() < MAX_PUBLICATIONS {
            self.write_pause.insert(url, now + HEALTH_INTERVAL);
        }
        log::warn!(target:crate::diagnostics::TARGET,"publication_result=rate_limited pause_ms={}",HEALTH_INTERVAL.as_millis());
    }
    fn filter_writes(&mut self, urls: &mut Vec<String>) {
        let now = Instant::now();
        self.write_pause.retain(|_, until| *until > now);
        urls.retain(|url| !self.write_pause.contains_key(url));
    }
    async fn send_to(&mut self, mut destinations: Vec<String>, signal: &Signal) -> Result<()> {
        let kind = match signal.body {
            Body::Connect { .. } => "connect",
            Body::Offer { .. } => "offer",
            Body::Answer { .. } => "answer",
            _ => "other",
        };
        for attempt in 1..=2 {
            self.collect_publications();
            let total = destinations.len();
            self.filter_writes(&mut destinations);
            let available = destinations.len();
            let start = Instant::now();
            let result = if available == 0 {
                Err(anyhow!("all recipient relays cooling down"))
            } else {
                let event = self.mailbox.seal_signal(signal)?;
                self.publish_event(
                    destinations.into_iter().map(|url| (url, true)).collect(),
                    event,
                )
                .await
            };
            log::info!(target:crate::diagnostics::TARGET,"signal_publish kind={kind} attempt={attempt} destinations={available} paused={} acknowledged={} elapsed_ms={}",total-available,result.is_ok(),start.elapsed().as_millis());
            if result.is_ok() || attempt == 2 || kind == "other" {
                return result.context("no recipient inbox acknowledged the encrypted signal");
            }
            self.peer_observed = false;
            self.outbound = None;
            destinations = self.recipient().await?;
            log::info!(target:crate::diagnostics::TARGET,"peer_list_source=retry_query destinations={}",destinations.len());
        }
        unreachable!()
    }
    async fn publish_event(
        &mut self,
        destinations: Vec<(String, bool)>,
        event: Event,
    ) -> Result<()> {
        ensure!(
            !destinations.is_empty() && destinations.len() <= TARGET + BOOTSTRAPS.len(),
            "invalid publication fanout"
        );
        let event = Arc::new(event);
        let event_id = event.id;
        // Prefer an eligible recipient already present in the inbox pool.
        // Relay URLs have been normalized and public-address-pinned on open.
        let primary = destinations
            .iter()
            .filter(|(_, eligible)| *eligible)
            .filter_map(|(url, _)| {
                self.mailbox
                    .relay_indices
                    .iter()
                    .enumerate()
                    .find(|(slot, index)| self.mailbox.live[*slot] && self.urls[**index] == *url)
                    .map(|(slot, _)| (slot, url.clone()))
            })
            .min_by_key(|(_, url)| {
                self.healthy
                    .get(url)
                    .map(|(rtt, _)| *rtt)
                    .unwrap_or(u64::MAX)
            });
        self.collect_publications();
        if self.outbound.as_ref().is_some_and(|(url, _, used)| {
            used.elapsed() >= HEALTH_INTERVAL
                || !destinations
                    .iter()
                    .any(|(destination, eligible)| *eligible && destination == url)
        }) {
            self.outbound = None;
        }
        let reusable = if primary.is_none() {
            self.outbound
                .as_ref()
                .map(|(url, _, _)| url.clone())
                .or_else(|| {
                    destinations
                        .iter()
                        .find(|(_, eligible)| *eligible)
                        .map(|(url, _)| url.clone())
                })
        } else {
            None
        };
        // Bound both running tasks and retained completion records. Ordinary
        // offer/answer traffic has at most two publication groups in flight.
        while self.publications.len() + destinations.len() > MAX_PUBLICATIONS {
            if let Some(result) = self.publications.join_next().await {
                self.record_publication(result);
            }
        }
        let mut remaining = destinations.len();
        for (url, eligible) in destinations {
            if primary
                .as_ref()
                .is_some_and(|(_, selected)| selected == &url)
            {
                continue;
            }
            let network = self.network.clone();
            let event = Arc::clone(&event);
            let keep = primary.is_none() && eligible;
            let socket = if reusable.as_ref() == Some(&url) {
                self.outbound
                    .take()
                    .filter(|(cached, _, used)| cached == &url && used.elapsed() < HEALTH_INTERVAL)
                    .map(|(_, socket, _)| socket)
            } else {
                None
            };
            self.publications.spawn(async move {
                let result = if keep {
                    publish_connected(&network, &url, &event, socket)
                        .await
                        .map(|socket| Some((url, Box::new(socket), Instant::now())))
                } else {
                    publish(&network, &url, &event).await.map(|()| None)
                };
                (event.id, eligible, result)
            });
        }
        let mut primary_slot = None;
        if let Some((slot, url)) = primary {
            let message = Message::Text(json!(["EVENT", event.as_ref()]).to_string().into());
            if matches!(
                tokio::time::timeout(IO_TIMEOUT, self.mailbox.sinks[slot].send(message)).await,
                Ok(Ok(()))
            ) {
                primary_slot = Some(slot);
            } else {
                self.mailbox.live[slot] = false;
                let network = self.network.clone();
                let event = Arc::clone(&event);
                self.publications.spawn(async move {
                    let result = publish(&network, &url, &event).await;
                    (event.id, true, result.map(|()| None))
                });
            }
        }
        // Each task retains the existing I/O timeout and continues polling
        // independently during ICE/DTLS. A fast matching ACK advances the
        // transaction without abandoning the other recipients. Dropping this
        // mailbox aborts all outstanding tasks through JoinSet's owned scope.
        let deadline = tokio::time::Instant::now() + IO_TIMEOUT;
        loop {
            let result = tokio::select! {
                item=self.mailbox.receive_item(None,primary_slot.map(|slot|(slot,event_id)),None),if primary_slot.is_some()=>{
                    match item {
                        Ok(Received::Acknowledged(true,_))=>return Ok(()),
                        Ok(Received::Acknowledged(false,limited))=>{
                            if let (true,Some(slot))=(limited,primary_slot){self.pause_writes(self.urls[self.mailbox.relay_indices[slot]].clone());}
                            primary_slot=None;remaining-=1;if remaining==0 {break;}
                        },
                        Err(_)=>{primary_slot=None;remaining-=1;if remaining==0 {break;}},
                        Ok(Received::Signal(signal))=>self.buffer_signal(signal),
                        Ok(Received::RelayControl(_,parts))=>self.observe_control(&parts),
                    }
                    continue;
                },
                result=self.publications.join_next(),if !self.publications.is_empty()=>result,
                _=tokio::time::sleep_until(deadline)=>break,
            };
            let Some(result) = result else { break };
            if let Some((id, eligible, accepted)) = self.record_publication(result) {
                if id == event_id {
                    if eligible && accepted {
                        return Ok(());
                    }
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
        bail!("no eligible relay acknowledged the event")
    }
    fn record_publication(
        &mut self,
        completed: std::result::Result<Publication, tokio::task::JoinError>,
    ) -> Option<(EventId, bool, bool)> {
        let (id, eligible, result) = completed.ok()?;
        let accepted = result.is_ok();
        if let Err(error) = &result {
            if let Some(limited) = error.downcast_ref::<Limited>() {
                self.pause_writes(limited.0.clone());
            } else {
                log::warn!(target:crate::diagnostics::TARGET,"publication_result=unacknowledged timeout={}",error.is::<tokio::time::error::Elapsed>());
            }
        }
        if let Ok(Some((url, socket, acknowledged_at))) = result {
            // The first successful eligible ACK supplies the cached socket.
            // Slower fanout completions must not replace that working socket.
            if self.outbound.is_none() {
                self.outbound = Some((url, *socket, acknowledged_at));
            }
        }
        Some((id, eligible, accepted))
    }
    fn collect_publications(&mut self) {
        while let Some(result) = self.publications.try_join_next() {
            self.record_publication(result);
        }
    }
    async fn receive(&mut self, session: Option<&str>) -> Result<Signal> {
        if session.is_none() {
            self.startup_probes = JoinSet::new();
        }
        if let Some(signal) = self.take_pending(session)? {
            return Ok(signal);
        }
        if session.is_some() {
            // A bounded offer/answer transaction must drain its existing
            // subscriptions immediately. Catalogue/probe/advertisement work
            // can otherwise consume the peer's independent ICE startup budget
            // while its answer is already queued. Resume maintenance while
            // idle or after authentication; keep transport deadlines intact.
            tokio::time::timeout(Duration::from_secs(30), self.receive_loop(session)).await?
        } else {
            self.receive_loop(None).await
        }
    }
    async fn receive_loop(&mut self, session: Option<&str>) -> Result<Signal> {
        loop {
            if let Some(signal) = self.take_pending(session)? {
                return Ok(signal);
            }
            self.mailbox.report_health();
            let has_streams = !self.mailbox.streams.is_empty();
            if session.is_some() && !has_streams && self.refreshes.is_empty() {
                bail!("all Nostr inbox sockets closed");
            }
            tokio::select! {
                result=self.mailbox.receive_item(session,None,None),if has_streams=>match result {
                    Ok(Received::Signal(signal))=>return Ok(*signal),
                    Ok(Received::RelayControl(_,parts))=>{
                        self.observe_control(&parts);
                        if session.is_none() || self.mailbox.locked_peer.is_some(){tokio::task::yield_now().await;}
                    },
                    Ok(Received::Acknowledged(..))=>{},
                    Err(_)=>{self.mailbox.live.fill(false);self.next_tick=Instant::now();}
                },
                result=self.refreshes.join_next(),if !self.refreshes.is_empty()=>{
                    match result {
                        Some(Ok(Ok(Some(work))))=>self.apply_refresh(work).await,
                        Some(Ok(Ok(None)))=>{},
                        _=>log::warn!(target:crate::diagnostics::TARGET,"automatic_relays=degraded"),
                    }
                },
                result=self.publications.join_next(),if !self.publications.is_empty()=>{
                    if let Some(result)=result {self.record_publication(result);}
                },
                _=tokio::time::sleep_until(self.next_tick.into()),if session.is_none()=>{
                    self.schedule_refresh();
                    self.ping_live().await?;
                }
            }
        }
    }
    fn schedule_refresh(&mut self) {
        self.next_tick = Instant::now() + HEALTH_INTERVAL;
        if !self.refreshes.is_empty() {
            return;
        }
        self.expire_relays(Instant::now());
        let mut mailbox = Mailbox::empty(self.mailbox.keys.clone(), self.mailbox.peer, true);
        mailbox.protection = self.mailbox.protection.clone();
        mailbox.allowed = self.mailbox.allowed.clone();
        mailbox.locked_peer = self.mailbox.locked_peer;
        mailbox.presence = self.mailbox.presence.clone();
        mailbox.observer = self.mailbox.observer.clone();
        mailbox.instance = self.mailbox.instance.clone();
        let handle = self.refresh_handle();
        let mut work = Box::new(Self {
            mailbox,
            socket_owner: handle.clone(),
            urls: Vec::new(),
            anchors: self.anchors.clone(),
            feeds: self.feeds.clone(),
            network: self.network.clone(),
            cache: self.cache.clone(),
            cache_path: self.cache_path.clone(),
            healthy: self.healthy.clone(),
            cooldown: self.cooldown.clone(),
            write_pause: self.write_pause.clone(),
            next_tick: self.next_tick,
            next_catalogue: self.next_catalogue,
            advertised: self.advertised.clone(),
            startup_probes: JoinSet::new(),
            publications: JoinSet::new(),
            outbound: None,
            pending: VecDeque::new(),
            refreshes: JoinSet::new(),
            executor: None,
            persist: false,
            retained_urls: self.active_urls(),
            peer_observed: self.peer_observed,
        });
        // Owned work opens replacement subscriptions before advertising them.
        // It never owns/blocks the currently active receiver or writes its cache.
        self.refreshes.spawn_on(
            async move {
                let span = crate::diagnostics::RelayRefresh::begin();
                let result = work.tick().await;
                span.finish(result.is_ok());
                result?;
                Ok(Some(work))
            },
            &handle,
        );
    }
    fn refresh_handle(&self) -> tokio::runtime::Handle {
        self.executor
            .as_ref()
            .map(|e| e.handle.clone())
            .unwrap_or_else(tokio::runtime::Handle::current)
    }
    async fn apply_refresh(&mut self, mut work: Box<Self>) {
        let started = Instant::now();
        // Keep all fresh replay guards and early messages through make-before-
        // break. Old messages already seen by the live receiver are not replayed.
        let mut seen = std::mem::take(&mut self.mailbox.seen);
        for signal in work.pending.drain(..) {
            let key = work.mailbox.replay_key(&signal);
            if !seen.iter().any(|(old, _)| *old == key) {
                self.buffer_signal(signal);
            }
        }
        for entry in std::mem::take(&mut work.mailbox.seen) {
            if seen.len() < 128 && !seen.iter().any(|(key, _)| *key == entry.0) {
                seen.push_back(entry);
            }
        }
        work.mailbox.seen = seen;
        if let Some(peer) = self.cache.peer.take() {
            if newer_event(&peer, work.cache.peer.as_ref()) {
                work.cache.peer = Some(peer);
            }
        }
        let mut retired = None;
        if !work.mailbox.sinks.is_empty() {
            work.mailbox.protection = self.mailbox.protection.clone();
            work.mailbox.peer = self.mailbox.peer;
            work.mailbox.locked_peer = self.mailbox.locked_peer;
            retired = Some((
                std::mem::replace(&mut self.socket_owner, work.socket_owner),
                std::mem::replace(&mut self.mailbox, work.mailbox),
            ));
            self.urls = work.urls;
            self.advertised = work.advertised;
        } else {
            // Policy-only refresh: retain the original socket/ping/replay state.
            self.mailbox.seen = work.mailbox.seen;
        }
        self.cache = work.cache;
        self.peer_observed |= work.peer_observed;
        self.healthy = work.healthy;
        self.cooldown = work.cooldown;
        self.next_catalogue = work.next_catalogue;
        // Commit replay state and the socket set atomically before yielding.
        let replaced = retired.is_some();
        if let Some((owner, old)) = retired {
            // The first set belongs to the startup reactor. Later sets can
            // belong to the isolated worker. Retire on the registering runtime
            // outside the commit, independently of slow advertisement ACKs.
            self.refreshes.spawn_on(
                async move {
                    let mut old = old;
                    old.rejected.flush();
                    drop(old);
                    Ok(None)
                },
                &owner,
            );
        }
        if !work.publications.is_empty() {
            // Preserve owned fanout until it completes; no fabricated ACK/result
            // is injected into the live publication demultiplexer.
            let mut publications = work.publications;
            let handle = self.refresh_handle();
            self.refreshes.spawn_on(
                async move {
                    while publications.join_next().await.is_some() {}
                    Ok(None)
                },
                &handle,
            );
        }
        let commit_us = started.elapsed().as_micros();
        tokio::task::yield_now().await;
        let saving = Instant::now();
        self.save().await;
        log::info!(target:crate::diagnostics::TARGET,"relay_handoff replaced={replaced} commit_us={commit_us} cache_us={}",saving.elapsed().as_micros());
    }
    fn buffer_signal(&mut self, signal: Box<Signal>) {
        // Presence has its own monitor/receiver. Historical heartbeats and
        // queries must never evict a correlated offer/answer before its ACK.
        if matches!(signal.body, Body::Presence { .. } | Body::PresenceQuery) {
            return;
        }
        if let Body::Candidates { snapshot: new } = &signal.body {
            if let Some(old) = self.pending.iter_mut().find(|old| {
                old.session == signal.session && matches!(old.body, Body::Candidates { .. })
            }) {
                let Body::Candidates { snapshot: previous } = &old.body else {
                    return;
                };
                if new.candidates.len() > previous.candidates.len()
                    || (new.candidates.len() == previous.candidates.len() && new.complete)
                {
                    *old = signal;
                }
                return;
            }
        }
        if self.pending.len() < 8 {
            self.pending.push_back(signal);
        }
    }
    fn take_pending(&mut self, session: Option<&str>) -> Result<Option<Signal>> {
        let now = unix_seconds()?;
        self.pending.retain(|signal| signal.expires > now);
        Ok(self
            .pending
            .iter()
            .position(|signal| session.is_none_or(|id| id == signal.session))
            .and_then(|index| self.pending.remove(index))
            .map(|signal| *signal))
    }
}

#[cfg(test)]
#[derive(Clone)]
struct FixtureNetwork {
    addresses: BTreeMap<String, std::net::SocketAddr>,
    connector: tokio_tungstenite::Connector,
}

#[cfg(test)]
mod permitted_client_tests {
    use super::*;
    #[test]
    fn authenticated_clients_share_one_admission_and_preserve_distinct_pins() {
        let host = crate::secure::Identity::generate();
        let first = crate::secure::Identity::generate();
        let second = crate::secure::Identity::generate();
        let stranger = crate::secure::Identity::generate();
        let host_peer = host.public.clone();
        let mut mailbox = Mailbox::empty(host.keys.clone(), first.public.nostr, false);
        mailbox.protection = Some(Arc::new(super::super::Protection {
            identity: host.into(),
            peer: first.public.clone(),
        }));
        let mut inbox = Inbox::Manual(Box::new(mailbox));
        inbox.permit_clients(&[second.public.to_string()]).unwrap();
        let signal = Signal::new(session_id().unwrap(), Body::Discover).unwrap();
        let unseal = |inbox: &mut Inbox, identity: &crate::secure::Identity| {
            let event = super::super::protected_seal(identity, &host_peer, &signal).unwrap();
            inbox
                .mailbox_mut()
                .unseal_signal(&event, unix_seconds().unwrap())
        };
        assert!(unseal(&mut inbox, &stranger).is_err());
        let accepted = unseal(&mut inbox, &first).unwrap();
        inbox.select_sender(&accepted).unwrap();
        inbox.lock_client(true);
        let other = unseal(&mut inbox, &second).unwrap();
        assert!(inbox.select_sender(&other).is_err());
        assert_eq!(
            inbox.protection().unwrap().peer.to_string(),
            first.public.to_string()
        );
        inbox.lock_client(false);
        inbox.select_sender(&other).unwrap();
        assert_eq!(
            inbox.protection().unwrap().peer.to_string(),
            second.public.to_string()
        );
        inbox.lock_client(true);
        assert!(inbox.select_sender(&accepted).is_err());
        let serialized = serde_json::to_string(&other).unwrap();
        assert!(!serialized.contains("authenticated_peer"));
        assert!(serde_json::from_str::<Signal>(&serialized)
            .unwrap()
            .authenticated_peer
            .is_none());
        let mut duplicates = vec![first.public.to_string(); crate::config::MAX_PEERS];
        assert!(crate::config::validate_peers(&second.public.to_string(), &duplicates).is_err());
        duplicates.truncate(1);
        assert!(crate::config::validate_peers(&first.public.to_string(), &duplicates).is_err());
        assert!(crate::config::validate_peers("invalid", &duplicates).is_err());
        assert!(
            crate::config::validate_peers(&first.public.to_string(), &["invalid".into()]).is_err()
        );
    }
}
