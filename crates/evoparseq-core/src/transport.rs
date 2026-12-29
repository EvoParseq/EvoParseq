//! Standard ICE/DTLS below the independent EvoParseq application protocol.
//! No RTP, SCTP, Parsec/Phaze session runtime or second GUI is linked.
use crate::diagnostics::step;
use crate::{negotiation::Hello, route::Attempt, signaling::Description};
use anyhow::{anyhow, ensure, Result};
use dtls::{
    config::{ClientAuthType, Config, ExtendedMasterSecretType},
    conn::DTLSConn,
    crypto::Certificate,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot, watch};
use webrtc_ice::{
    agent::{
        agent_config::AgentConfig,
        agent_stats::{CandidatePairStats, CandidateStats},
        Agent,
    },
    candidate::{candidate_base::unmarshal_candidate, CandidateType},
    network_type::NetworkType,
    url::Url,
};
use zeroize::ZeroizeOnDrop;
#[path = "gateway.rs"]
mod gateway;
#[path = "nat_window.rs"]
mod nat_window;
#[cfg(test)]
#[path = "turn_tests.rs"]
mod turn_tests;
#[cfg(windows)]
#[path = "windows_qos.rs"]
mod windows_qos;

fn ice_pair_note(
    pair: &CandidatePairStats,
    local: &[CandidateStats],
    remote: &[CandidateStats],
) -> String {
    let endpoint = |id: &str, candidates: &[CandidateStats]| {
        candidates
            .iter()
            .find(|c| c.id == id)
            .and_then(|c| c.ip.parse::<std::net::IpAddr>().ok())
            .map_or("N/A", |ip| if ip.is_ipv4() { "IPv4" } else { "IPv6" })
    };
    // The pinned ICE getter does not populate requests_sent. Its default zero
    // is not a measurement; never report it as evidence that no check was sent.
    format!("ice_check_pair local={} remote={} state={:?} nominated={} validated_responses={} requests_sent=N/A",
        endpoint(&pair.local_candidate_id, local), endpoint(&pair.remote_candidate_id, remote),
        pair.state, pair.nominated, pair.responses_received)
}
#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct Turn {
    pub username: String,
    pub password: String,
    pub expires: u64,
}
impl Turn {
    pub fn validate(&self, now: u64) -> Result<()> {
        ensure!(
            !self.username.is_empty()
                && self.username.len() <= 1024
                && !self.password.is_empty()
                && self.password.len() <= 1024,
            "invalid TURN credentials"
        );
        ensure!(
            self.expires > now.saturating_add(60) && self.expires <= now.saturating_add(86400),
            "TURN credentials expire too soon or exceed the host limit"
        );
        Ok(())
    }
    pub fn from_environment() -> Result<Self> {
        let credentials = Self {
            username: std::env::var("EVOPARSEQ_CF_TURN_USERNAME")?,
            password: std::env::var("EVOPARSEQ_CF_TURN_PASSWORD")?,
            expires: std::env::var("EVOPARSEQ_CF_TURN_EXPIRES")?.parse()?,
        };
        credentials.validate(crate::signaling::unix_seconds()?)?;
        Ok(credentials)
    }
}
/// Credentials belong to the allocating receiver, never to the capture host.
pub trait TurnProvider {
    fn port_mapping(&self) -> bool {
        false
    }
    fn available(&self) -> bool;
    fn credentials(&mut self, attempt: Attempt) -> impl std::future::Future<Output = Result<Turn>>;
}
pub struct EnvironmentTurn;
impl TurnProvider for EnvironmentTurn {
    fn available(&self) -> bool {
        [
            "EVOPARSEQ_CF_TURN_USERNAME",
            "EVOPARSEQ_CF_TURN_PASSWORD",
            "EVOPARSEQ_CF_TURN_EXPIRES",
        ]
        .iter()
        .all(|key| std::env::var_os(key).is_some())
    }
    async fn credentials(&mut self, _: Attempt) -> Result<Turn> {
        Turn::from_environment()
    }
}
fn public_v4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a >= 224
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || (a == 100 && (64..=127).contains(&b))
        || (a == 198 && (18..=19).contains(&b))
        || (a == 192 && b == 0 && c == 0))
}
fn usable_direct_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(_) => true,
        std::net::IpAddr::V6(v) => {
            !v.is_unspecified()
                && !v.is_multicast()
                && !v.is_unicast_link_local()
                && v.to_ipv4_mapped().is_none()
        }
    }
}
// Only a paired peer's fresh, measured server-reflexive address may supply
// a hint. No arbitrary ranges or additional target addresses are accepted.
fn predicted_ports(address: std::net::SocketAddr, raw: &str) -> Vec<u16> {
    let std::net::IpAddr::V4(ip) = address.ip() else {
        return vec![];
    };
    if !public_v4(ip) || address.port() < 1024 {
        return vec![];
    }
    let Some(step) = raw
        .rsplit_once(" epq-step ")
        .and_then(|(_, v)| v.parse::<i32>().ok())
        .filter(|s| matches!(s,-8..=-1|1..=8))
    else {
        return vec![];
    };
    let base = i32::from(address.port());
    let mut ports = Vec::with_capacity(3);
    for delta in [step, step * 2, step + step.signum()] {
        if let Ok(port @ 1024..) = u16::try_from(base + delta) {
            if !ports.contains(&port) {
                ports.push(port);
            }
        }
    }
    ports
}
pub struct Endpoint {
    gateway: Option<gateway::Control>,
    remote_mapping: std::sync::OnceLock<(std::net::SocketAddr, &'static str)>,
    probe_available: std::sync::atomic::AtomicBool,
    pub agent: Agent,
    certificate: Certificate,
    peer_p384: Option<Vec<u8>>,
}
pub(crate) struct Gathering {
    window: nat_window::Window,
    updates: watch::Receiver<crate::candidate_exchange::Snapshot>,
}
impl Gathering {
    pub(crate) fn snapshot(&mut self) -> crate::candidate_exchange::Snapshot {
        let mut snapshot = self.updates.borrow_and_update().clone();
        self.window.decorate(&mut snapshot.candidates);
        snapshot
    }
    pub(crate) fn ready(
        &mut self,
        endpoint: &Endpoint,
        local: &mut Description,
        offer: Option<(&[String], tokio::time::Instant)>,
    ) {
        if endpoint.peer_p384.is_some()
            && endpoint
                .probe_available
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.window
                .prepare(&mut local.candidates, offer, tokio::time::Instant::now());
        }
    }
    pub(crate) fn coordinate(
        &mut self,
        endpoint: &Endpoint,
        local: &[String],
        remote: &Description,
    ) -> impl FnOnce(&Endpoint) + use<> {
        if let Some(peer) = &endpoint.peer_p384 {
            let plan =
                self.window
                    .schedule(local, &remote.candidates, peer, tokio::time::Instant::now());
            endpoint.agent.schedule_probes(plan);
        }
        let history = self.window.clone();
        move |endpoint| {
            if let Some(pair) = endpoint.agent.get_selected_candidate_pair() {
                history.remember(
                    pair.local.measured_socket(),
                    pair.remote.coordinated_rank(),
                    pair.remote.measured_socket(),
                );
            }
        }
    }
    pub(crate) async fn changed(&mut self) -> Result<()> {
        self.updates.changed().await.map_err(Into::into)
    }
    pub(crate) async fn initial(&mut self, endpoint: &Endpoint) -> Result<Description> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = self.snapshot();
                snapshot.validate()?;
                if !snapshot.candidates.is_empty() {
                    return endpoint.describe(snapshot.candidates).await;
                }
                if snapshot.complete {
                    return Err(anyhow::Error::new(NoCandidates));
                }
                self.changed().await?;
            }
        })
        .await
        .map_err(|_| Unreachable)?
    }
}
#[derive(Debug)]
pub(crate) struct NoCandidates;
impl std::fmt::Display for NoCandidates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ICE gathering completed without local candidates")
    }
}
impl std::error::Error for NoCandidates {}
#[derive(Debug)]
pub struct Unreachable;
impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ICE could not establish this route")
    }
}
impl std::error::Error for Unreachable {}
impl Endpoint {
    // Match only the actual selected socket. A wildcard or a relay's public
    // address cannot identify the adapter carrying this media session.
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
    pub(crate) fn media_ip(&self) -> Option<std::net::IpAddr> {
        let pair = self.agent.get_selected_candidate_pair()?;
        let local = &pair.local;
        let ip = if local.candidate_type() == CandidateType::Relay {
            local.related_address()?.address.parse().ok()?
        } else {
            local.get_conn()?.local_addr().ok()?.ip()
        };
        (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
    }

    pub(crate) fn secure(
        &mut self,
        protection: Option<&Arc<crate::signaling::Protection>>,
    ) -> Result<()> {
        if let Some(p) = protection {
            self.certificate = Certificate::from_p384_secret(
                &p.identity.signing_secret(),
                vec!["evoparseq.invalid".into()],
            )?;
            self.peer_p384 = Some(p.peer.signing_public_bytes());
        }
        Ok(())
    }

    pub fn require_receiver_route(&self, attempt: Attempt) -> Result<()> {
        let pair = self
            .agent
            .get_selected_candidate_pair()
            .ok_or_else(|| anyhow!("ICE route evidence is unavailable"))?;
        ensure!(
            if attempt == Attempt::Direct {
                pair.local.candidate_type() != CandidateType::Relay
                    && pair.remote.candidate_type() != CandidateType::Relay
            } else {
                pair.local.candidate_type() == CandidateType::Relay
            },
            "selected ICE route does not satisfy receiver policy"
        );
        Ok(())
    }
    pub(crate) fn allow_mapping(&mut self, enabled: bool) {
        log::info!(target:crate::diagnostics::TARGET,"nat_gateway_permitted={enabled}");
        if enabled
            && self.peer_p384.is_some()
            && self
                .probe_available
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.gateway = Some(gateway::Control::new());
        }
    }
    pub(crate) fn start_gathering(&self) -> Result<Gathering> {
        let (sender, updates) = watch::channel(crate::candidate_exchange::Snapshot::default());
        let done = Arc::new(std::sync::atomic::AtomicBool::new(self.gateway.is_none()));
        if let Some(g) = &self.gateway {
            g.start(sender.clone(), done.clone());
        }
        self.agent.on_candidate(Box::new(move |candidate| {
            sender.send_modify(|snapshot| match candidate {
                Some(candidate) => {
                    log::info!(target:crate::diagnostics::TARGET,"ice_candidate side=local type={} network={}",candidate.candidate_type(),candidate.network_type());
                    let candidate = candidate.marshal();
                    if snapshot.candidates.len() < 32 && !snapshot.candidates.contains(&candidate) {
                        snapshot.candidates.push(candidate);
                    }
                }
                None => snapshot.complete = done.swap(true,std::sync::atomic::Ordering::AcqRel),
            });
            Box::pin(async {})
        }));
        self.agent.gather_candidates()?;
        Ok(Gathering {
            updates,
            window: Default::default(),
        })
    }
    pub async fn new(attempt: Attempt, turn: Option<&Turn>, loopback: bool) -> Result<Self> {
        Self::for_route(attempt, turn, loopback, attempt == Attempt::Direct).await
    }
    pub(crate) async fn for_route(
        attempt: Attempt,
        turn: Option<&Turn>,
        loopback: bool,
        measure_mapping: bool,
    ) -> Result<Self> {
        ensure!(attempt != Attempt::Tailcat, "Tailcat is not an ICE route");
        let mut urls = Vec::new();
        let candidate_types = if attempt == Attempt::Direct {
            if !loopback {
                urls.push(Url::parse_url("stun:stun.cloudflare.com:3478")?);
            }
            vec![
                CandidateType::Host,
                CandidateType::ServerReflexive,
                CandidateType::PeerReflexive,
            ]
        } else {
            let turn = turn.ok_or_else(|| {
                anyhow!("Cloudflare TURN short-lived credentials are not configured")
            })?;
            turn.validate(crate::signaling::unix_seconds()?)?;
            let address = match attempt {
                Attempt::TurnUdp => "turn:turn.cloudflare.com:3478?transport=udp",
                Attempt::TurnTcp => "turn:turn.cloudflare.com:3478?transport=tcp",
                Attempt::TurnTls => "turns:turn.cloudflare.com:443?transport=tcp",
                _ => unreachable!(),
            };
            let mut url = Url::parse_url(address)?;
            url.username = turn.username.clone();
            url.password = turn.password.clone();
            urls.push(url);
            vec![CandidateType::Relay]
        };
        Self::configured(urls, candidate_types, loopback, measure_mapping).await
    }
    async fn configured(
        urls: Vec<Url>,
        candidate_types: Vec<CandidateType>,
        loopback: bool,
        measure_mapping: bool,
    ) -> Result<Self> {
        let direct = measure_mapping
            && !loopback
            && candidate_types.contains(&CandidateType::ServerReflexive);
        #[cfg(windows)]
        webrtc_ice::socket_qos::observe(|transport, status| {
            log::info!(target: crate::diagnostics::TARGET,
                "qwave route={transport} applied={} dscp={:?} l2={:?} error={:?}",
                status.applied,status.configured_dscp,status.configured_l2,status.error);
        });
        let agent = Agent::new(AgentConfig {
            #[cfg(windows)]
            turn_tcp_qos: !loopback,
            ip_filter: Arc::new(direct.then(|| {
                Box::new(usable_direct_ip) as webrtc_ice::agent::agent_config::IpFilterFn
            })),
            mapping_servers: direct.then(|| {
                [
                    "stun.l.google.com:19302".into(),
                    "global.stun.twilio.com:3478".into(),
                ]
            }),
            urls,
            candidate_types,
            network_types: vec![NetworkType::Udp4, NetworkType::Udp6],
            include_loopback: loopback,
            ..Default::default()
        })
        .await?;
        #[cfg(windows)]
        if !loopback {
            windows_qos::install(&agent);
        }
        let certificate = Certificate::generate_self_signed(vec!["evoparseq.invalid".into()])?;
        Ok(Self {
            gateway: None,
            remote_mapping: Default::default(),
            probe_available: direct.into(),
            agent,
            certificate,
            peer_p384: None,
        })
    }
    pub async fn description(&self) -> Result<Description> {
        let (done, wait) = oneshot::channel();
        let mut done = Some(done);
        self.agent.on_candidate(Box::new(move |candidate| {
            if candidate.is_none() {
                if let Some(done) = done.take() {
                    let _ = done.send(());
                }
            }
            Box::pin(async {})
        }));
        self.agent.gather_candidates()?;
        step("ice_gather", async {
            tokio::time::timeout(Duration::from_secs(10), wait)
                .await
                .map_err(|_| Unreachable)??;
            Ok(())
        })
        .await?;
        let gathered = self.agent.get_local_candidates().await?;
        log::info!(target:crate::diagnostics::TARGET,"local_candidates={} host={} server_reflexive={} relay={}",gathered.len(),gathered.iter().filter(|c|c.candidate_type()==CandidateType::Host).count(),gathered.iter().filter(|c|c.candidate_type()==CandidateType::ServerReflexive).count(),gathered.iter().filter(|c|c.candidate_type()==CandidateType::Relay).count());
        let candidates = gathered.iter().map(|c| c.marshal()).collect();
        self.describe(candidates).await
    }
    async fn describe(&self, candidates: Vec<String>) -> Result<Description> {
        let (ufrag, password) = self.agent.get_local_user_credentials().await;
        let description = Description {
            tailcat: None,
            gpus: None,
            ufrag,
            password,
            candidates,
            fingerprint: Sha256::digest(self.certificate.certificate[0].as_ref()).to_vec(),
            hello: Hello::implemented().encode()?,
        };
        description.validate()?;
        Ok(description)
    }
    pub async fn establish(&self, remote: &Description, client: bool) -> Result<DTLSConn> {
        self.prepare_remote(remote)?;
        self.establish_prepared(remote, client).await
    }
    async fn failed_ice_diagnostics(&self) {
        if !log::log_enabled!(target:crate::diagnostics::TARGET, log::Level::Info) {
            return;
        }
        let snapshot = async {
            tokio::join!(
                self.agent.get_candidate_pairs_stats(),
                self.agent.get_local_candidates_stats(),
                self.agent.get_remote_candidates_stats()
            )
        };
        // Optional observation cannot indefinitely delay the normal fallback.
        match tokio::time::timeout(Duration::from_millis(100), snapshot).await {
            Ok((pairs, local, remote)) => {
                log::info!(target:crate::diagnostics::TARGET,"ice_check_pairs={} logged={}",pairs.len(),pairs.len().min(32));
                for pair in pairs.iter().take(32) {
                    log::info!(target:crate::diagnostics::TARGET,"{}",ice_pair_note(pair,&local,&remote));
                }
            }
            Err(_) => log::warn!(target:crate::diagnostics::TARGET,"ice_check_pairs=unavailable"),
        }
    }
    pub(crate) fn prepare_remote(&self, remote: &Description) -> Result<()> {
        remote.validate()?;
        Hello::implemented().negotiate(&Hello::decode(&remote.hello)?, crate::negotiation::H264)?;
        self.add_candidates(&remote.candidates)
    }
    pub(crate) fn add_candidates(&self, candidates: &[String]) -> Result<()> {
        for raw in candidates {
            let candidate: Arc<dyn webrtc_ice::candidate::Candidate + Send + Sync> =
                Arc::new(unmarshal_candidate(raw)?);
            log::info!(target:crate::diagnostics::TARGET,"ice_candidate side=remote type={} network={}",candidate.candidate_type(),candidate.network_type());
            self.agent.add_remote_candidate(&candidate)?;
            if self.peer_p384.is_some()
                && candidate.candidate_type() == CandidateType::ServerReflexive
                && candidate.network_type() == NetworkType::Udp4
                && candidate.component() == 1
                && self.agent.get_selected_candidate_pair().is_none()
            {
                if let Some(kind) = raw
                    .strip_suffix(" epq-map pcp")
                    .map(|_| "PCP")
                    .or_else(|| raw.strip_suffix(" epq-map nat-pmp").map(|_| "NAT-PMP"))
                {
                    let _ = self.remote_mapping.set((candidate.addr(), kind));
                }
                let ports = predicted_ports(candidate.addr(), raw);
                if !ports.is_empty()
                    && self
                        .probe_available
                        .swap(false, std::sync::atomic::Ordering::Relaxed)
                {
                    use webrtc_ice::candidate::{
                        candidate_base::CandidateBaseConfig,
                        candidate_server_reflexive::CandidateServerReflexiveConfig,
                    };
                    log::info!(target:crate::diagnostics::TARGET,"nat_prediction=sequential candidates={}",ports.len());
                    let coordinated = raw.contains(" epq-sync 1 epq-step ");
                    let mut round = Vec::with_capacity(ports.len());
                    for (i, port) in ports.into_iter().enumerate() {
                        let cfg = CandidateServerReflexiveConfig {
                            base_config: CandidateBaseConfig {
                                network: "udp4".into(),
                                address: candidate.address(),
                                port,
                                component: 1,
                                ..Default::default()
                            },
                            ..Default::default()
                        };
                        if let Ok(hint) = cfg.new_candidate_server_reflexive() {
                            let probe: Arc<dyn webrtc_ice::candidate::Candidate + Send + Sync> =
                                Arc::new(if coordinated {
                                    hint.coordinated(1 + i as u8)
                                } else {
                                    hint.tentative()
                                });
                            round.push(probe);
                        }
                    }
                    self.agent.add_probe_round(round);
                }
            }
        }
        Ok(())
    }
    pub(crate) async fn establish_prepared(
        &self,
        remote: &Description,
        client: bool,
    ) -> Result<DTLSConn> {
        let began = std::time::Instant::now();
        let (_cancel, rx) = mpsc::channel(1);
        log::info!(target:crate::diagnostics::TARGET,"remote_candidates={}",remote.candidates.len());
        let outcome = step("ice_connect", async {
            let raw: Arc<dyn webrtc_util::Conn + Send + Sync> = if client {
                tokio::time::timeout(
                    Duration::from_secs(8),
                    self.agent
                        .dial(rx, remote.ufrag.clone(), remote.password.clone()),
                )
                .await
                .map_err(|_| Unreachable)??
            } else {
                tokio::time::timeout(
                    Duration::from_secs(8),
                    self.agent
                        .accept(rx, remote.ufrag.clone(), remote.password.clone()),
                )
                .await
                .map_err(|_| Unreachable)??
            };
            Ok(raw)
        })
        .await;
        if outcome.is_err() {
            self.failed_ice_diagnostics().await;
        }
        let raw = outcome?;
        ensure!(
            self.agent.get_selected_candidate_pair().is_some(),
            "ICE completed without selected-pair evidence"
        );
        self.authenticate(raw, remote, client, began).await
    }
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-client")))]
    pub(crate) fn tailcat_description(&self, address: String) -> Result<Description> {
        ensure!(self.peer_p384.is_some(), "Tailcat requires secure pairing");
        let d = Description {
            tailcat: Some(address),
            ufrag: String::new(),
            password: String::new(),
            candidates: vec![],
            gpus: None,
            fingerprint: Sha256::digest(self.certificate.certificate[0].as_ref()).to_vec(),
            hello: crate::tailcat::path::hello().encode()?,
        };
        d.validate()?;
        Ok(d)
    }
    pub(crate) async fn authenticate(
        &self,
        raw: Arc<dyn webrtc_util::Conn + Send + Sync>,
        remote: &Description,
        client: bool,
        began: std::time::Instant,
    ) -> Result<DTLSConn> {
        let fingerprint = remote.fingerprint.clone();
        let peer_p384 = self.peer_p384.clone();
        let verify = Arc::new(
            move |certificates: &[Vec<u8>], _: &[rustls::pki_types::CertificateDer<'static>]| {
                if certificates.first().is_some_and(|cert| {
                    Sha256::digest(cert).as_slice() == fingerprint.as_slice()
                        && peer_p384.as_ref().is_none_or(|pin| {
                            dtls::crypto::p384_certificate_public(cert)
                                .is_ok_and(|public| public == *pin)
                        })
                }) {
                    Ok(())
                } else {
                    Err(dtls::Error::Other(
                        "authenticated Nostr certificate pin mismatch".into(),
                    ))
                }
            },
        );
        let mut config = Config {
            certificates: vec![self.certificate.clone()],
            client_auth: ClientAuthType::RequireAnyClientCert,
            extended_master_secret: ExtendedMasterSecretType::Require,
            // Self-signed endpoint certificates use the mandatory authenticated
            // fingerprint callback instead of a public-CA hostname contract.
            insecure_skip_verify: true,
            verify_peer_certificate: Some(verify),
            mtu: 1200,
            ..Default::default()
        };
        if self.peer_p384.is_some() {
            config.cipher_suites =
                vec![dtls::cipher_suite::CipherSuiteId::Tls_Ecdhe_Ecdsa_With_Aes_256_Gcm_Sha384];
            config.signature_schemes =
                vec![dtls::signature_hash_algorithm::SignatureScheme::EcdsaWithP384AndSha384];
            config.elliptic_curves = vec![dtls::curve::named_curve::NamedCurve::P384];
        }
        step("dtls_handshake", async {
            let connection=tokio::time::timeout(
                Duration::from_secs(8),
                DTLSConn::new(raw, config, client, None),
            )
            .await??;
            if self.peer_p384.is_some(){
                if !connection.classical_p384_aes256().await {
                    let _=connection.close().await;
                    anyhow::bail!("Negotiated security profile mismatch");
                }
                log::info!(target:crate::diagnostics::TARGET,"security_profile=ECDHE_P384_ECDSA_P384_AES256GCM_SHA384");
            }
            log::info!(target:crate::diagnostics::TARGET,"ice_dtls_elapsed_ms={}",began.elapsed().as_millis());
            Ok(connection)
        })
        .await
    }
    pub fn report_selection(&self, attempt: Attempt) -> Option<crate::control::IcePath> {
        let pair = self.agent.get_selected_candidate_pair()?;
        if let Some(g) = &self.gateway {
            g.selected(pair.local.addr(), pair.remote.addr());
        }
        if log::log_enabled!(target:crate::diagnostics::TARGET,log::Level::Info) {
            let (scheduled, validated, last_rtt_us) = pair.check_evidence();
            log::info!(target:crate::diagnostics::TARGET,"nat_selected measured_socket={} peer_probe_rank={} ipv6={} remote_anchor={} fixed_anchor_lane={} checks_scheduled={} validated_responses={} last_ice_rtt_us={:?}",pair.local.measured_socket(),pair.remote.coordinated_rank(),pair.local.addr().is_ipv6(),pair.remote.measured_socket(),pair.local.measured_socket() && pair.remote.measured_socket(),scheduled,validated,last_rtt_us);
        }
        let path = crate::control::IcePath {
            mapped: self
                .remote_mapping
                .get()
                .filter(|(addr, _)| {
                    *addr == pair.remote.addr()
                        && pair.remote.candidate_type() == CandidateType::ServerReflexive
                })
                .map(|(_, kind)| *kind),
            local: pair.local.candidate_type(),
            remote: pair.remote.candidate_type(),
            predicted: pair.remote.is_probe(),
            ipv6: pair.local.addr().is_ipv6(),
        };
        log::info!(target:crate::diagnostics::TARGET,"authenticated_route={} carrier={attempt:?} ice_local={} ice_remote={} network={} selected_predicted={} method={}",self.selected_route().unwrap_or("Unknown"),path.local,path.remote,pair.local.network_type(),path.predicted,path.method(None));
        Some(path)
    }
    pub fn selected_route(&self) -> Option<&'static str> {
        self.agent.get_selected_candidate_pair().map(|pair| {
            if pair.local.candidate_type() == CandidateType::Relay
                || pair.remote.candidate_type() == CandidateType::Relay
            {
                "TURN"
            } else {
                "Direct"
            }
        })
    }
    pub async fn close(&self) {
        if let Some(g) = &self.gateway {
            g.stop().await;
        }
        let _ = self.agent.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ipv6_scope_is_not_lost_on_the_wire() {
        for addr in ["::", "ff02::1", "fe80::a", "::ffff:127.0.0.1"] {
            assert!(!usable_direct_ip(addr.parse().unwrap()));
        }
        for addr in ["2606:4700::1", "fd01::2", "192.168.1.3"] {
            assert!(usable_direct_ip(addr.parse().unwrap()));
        }
    }
    #[tokio::test]
    async fn auxiliary_mapping_uses_one_socket_and_only_trickles_a_consistent_step() {
        use tokio::net::UdpSocket;
        for (ports, expected) in [
            ([41000u16, 41002, 41004], true),
            ([41000; 3], false),
            ([41000, 41555, 41001], false),
        ] {
            let main = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let second = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let third = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let agent = Agent::new(AgentConfig {
                urls: vec![
                    Url::parse_url(&format!("stun:{}", main.local_addr().unwrap())).unwrap(),
                ],
                mapping_servers: Some([
                    second.local_addr().unwrap().to_string(),
                    third.local_addr().unwrap().to_string(),
                ]),
                candidate_types: vec![CandidateType::ServerReflexive],
                network_types: vec![NetworkType::Udp4],
                ..Default::default()
            })
            .await
            .unwrap();
            let endpoint = Endpoint {
                agent,
                certificate: Certificate::generate_self_signed(vec!["fixture.invalid".into()])
                    .unwrap(),
                peer_p384: None,
                gateway: None,
                remote_mapping: Default::default(),
                probe_available: false.into(),
            };
            let fixture = async {
                let mut sources = Vec::new();
                for (socket, port) in [
                    (&main, ports[0]),
                    (&main, ports[0]),
                    (&second, ports[1]),
                    (&third, ports[2]),
                ] {
                    let mut request = [0; 512];
                    let (len, src) = socket.recv_from(&mut request).await.unwrap();
                    assert!(len >= 20);
                    sources.push(src);
                    let mut response = vec![1, 1, 0, 12];
                    response.extend_from_slice(&request[4..20]);
                    response.extend_from_slice(&[0, 32, 0, 8, 0, 1]);
                    response.extend_from_slice(&(port ^ 0x2112u16).to_be_bytes());
                    response.extend_from_slice(&(0x7f000001u32 ^ 0x2112a442).to_be_bytes());
                    socket.send_to(&response, src).await.unwrap();
                }
                assert_ne!(sources[0], sources[1]);
                assert!(sources[..2].contains(&sources[2]));
                assert_eq!(sources[2], sources[3]);
            };
            let (description, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(endpoint.description(), fixture)
            })
            .await
            .unwrap();
            let candidates = description.unwrap().candidates;
            let stable = ports == [41000; 3];
            assert_eq!(candidates.len(), 1 + usize::from(expected || stable));
            assert_eq!(
                candidates.iter().any(|c| c.ends_with(" epq-step 0")),
                stable
            );
            assert_eq!(
                candidates.iter().any(|c| c.ends_with(" epq-step 2")),
                expected
            );
            endpoint.close().await;
        }
    }
    #[tokio::test]
    async fn paired_predictions_are_single_use_and_router_permission_is_explicit() {
        let mut e = Endpoint::new(Attempt::Direct, None, false).await.unwrap();
        e.allow_mapping(true);
        assert!(e.gateway.is_none());
        e.peer_p384 = Some(vec![0; 97]);
        e.allow_mapping(false);
        assert!(e.gateway.is_none());
        e.allow_mapping(true);
        assert!(e.gateway.is_some());
        let raw="a 1 udp 123 11.12.13.14 40000 typ srflx raddr 0.0.0.0 rport 1234 epq-sync 1 epq-step 2";
        e.add_candidates(&[
            raw.into(),
            raw.into(),
            "b 1 udp 123 11.12.13.15 41000 typ srflx raddr 0.0.0.0 rport 4321 epq-map pcp".into(),
        ])
        .unwrap();
        assert_eq!(e.remote_mapping.get().unwrap().1, "PCP");
        assert!(!e.probe_available.load(std::sync::atomic::Ordering::Relaxed));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if e.agent.get_remote_candidates_stats().await.len() >= 5 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(e.agent.get_remote_candidates_stats().await.len(), 5);
        e.close().await;
    }
    #[test]
    fn coordinated_lanes_and_measurement_reasons() {
        use webrtc_ice::agent::{mapping_evidence, round_order};
        let addr = |p| std::net::SocketAddr::from(([11, 12, 13, 14], p));
        for (ports, why) in [
            ([1, 1, 1], "stable"),
            ([3, 2, 1], "sequential"),
            ([0, 2, 3], "invalid_endpoint"),
            ([1, 2, 5], "inconsistent_step"),
            ([2, 12, 22], "step_out_of_range"),
        ] {
            assert_eq!(mapping_evidence(ports.map(addr)), why);
        }
        assert_eq!(
            mapping_evidence([addr(2), addr(3), "11.12.13.15:4".parse().unwrap()]),
            "address_changed"
        );
        assert_eq!(round_order(true, 1), 0);
        assert_eq!(round_order(false, 2), 1);
        assert!(round_order(false, 1) > 1);
        assert!(round_order(true, 0) > 1);
        assert_eq!(
            predicted_ports(addr(5000), "x epq-sync 1 epq-step -2"),
            [4998, 4996, 4997]
        );
    }
    #[test]
    fn mapping_observations_are_socket_scoped_and_predictions_are_bounded() {
        use webrtc_ice::agent::mapping_step;
        let ip = std::net::Ipv4Addr::new(11, 12, 13, 14);
        let addr = |p| std::net::SocketAddr::from((ip, p));
        for (ports, step) in [
            ([2000, 2000, 2000], Some(0)),
            ([2000, 2002, 2004], Some(2)),
            ([2000, 1999, 1998], Some(-1)),
            ([0, 1, 2], None),
            ([5000, 9000, 13000], None),
            ([2000, 2001, 2004], None),
        ] {
            assert_eq!(mapping_step(ports.map(addr)), step);
        }
        assert_eq!(
            mapping_step([addr(2000), addr(2001), "10.0.0.1:2002".parse().unwrap()]),
            None
        );
        assert_eq!(
            predicted_ports(addr(5000), "x epq-step 2"),
            [5002, 5004, 5003]
        );
        assert_eq!(predicted_ports(addr(5000), "x epq-step -1"), [4999, 4998]);
        for hint in ["", "x epq-step 0", "x epq-step 9", "x epq-step -2147483648"] {
            assert!(predicted_ports(addr(5000), hint).is_empty());
        }
        for endpoint in [
            "127.0.0.1:5000",
            "[::1]:5000",
            "192.168.1.1:5000",
            "100.64.1.1:5000",
            "11.12.13.14:65535",
        ] {
            assert!(predicted_ports(endpoint.parse().unwrap(), "x epq-step 2").is_empty());
        }
    }
    #[test]
    fn failed_pair_diagnostics_preserve_unknown_counters_and_resolve_only_measured_endpoints() {
        let pair = CandidatePairStats {
            local_candidate_id: "local".into(),
            remote_candidate_id: "remote".into(),
            responses_received: 3,
            ..Default::default()
        };
        let local = [CandidateStats {
            id: "local".into(),
            ip: "192.0.2.10".into(),
            port: 50000,
            ..Default::default()
        }];
        let remote = [CandidateStats {
            id: "remote".into(),
            ip: "2001:db8::1".into(),
            port: 50001,
            ..Default::default()
        }];
        let note = ice_pair_note(&pair, &local, &remote);
        for secret in ["192.0.2.10", "2001:db8", "50000", "50001"] {
            assert!(!note.contains(secret));
        }
        assert!(note.contains("local=IPv4"));
        assert!(note.contains("remote=IPv6"));
        assert!(note.contains("validated_responses=3 requests_sent=N/A"));
        let unknown = ice_pair_note(&pair, &[], &[]);
        assert!(unknown.contains("local=N/A remote=N/A"));
        let invalid = [CandidateStats {
            ip: "not an IP".into(),
            ..local[0].clone()
        }];
        assert!(ice_pair_note(&pair, &invalid, &remote).contains("local=N/A"));
    }
    #[tokio::test]
    async fn real_ice_dtls_connects_before_an_unresponsive_stun_gather_finishes() {
        let blackhole = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let agent = Agent::new(AgentConfig {
            urls: vec![Url::parse_url(&format!(
                "stun:127.0.0.1:{}",
                blackhole.local_addr().unwrap().port()
            ))
            .unwrap()],
            candidate_types: vec![
                CandidateType::Host,
                CandidateType::ServerReflexive,
                CandidateType::PeerReflexive,
            ],
            network_types: vec![NetworkType::Udp4],
            include_loopback: true,
            ..Default::default()
        })
        .await
        .unwrap();
        let a = Endpoint {
            gateway: None,
            remote_mapping: Default::default(),
            probe_available: false.into(),
            peer_p384: None,
            agent,
            certificate: Certificate::generate_self_signed(vec!["fixture.invalid".into()]).unwrap(),
        };
        let b = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
        let mut ag = a.start_gathering().unwrap();
        let mut bg = b.start_gathering().unwrap();
        let (ad, bd) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(ag.initial(&a), bg.initial(&b))
        })
        .await
        .unwrap();
        let (ad, bd) = (ad.unwrap(), bd.unwrap());
        a.prepare_remote(&bd).unwrap();
        b.prepare_remote(&ad).unwrap();
        let (ac, bc) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                a.establish_prepared(&bd, true),
                b.establish_prepared(&ad, false)
            )
        })
        .await
        .expect("STUN gathering blocked host-candidate connectivity");
        let (ac, bc) = (ac.unwrap(), bc.unwrap());
        assert_eq!(
            a.report_selection(Attempt::Direct)
                .unwrap()
                .method(Some(false)),
            "Host ↔ Host"
        );
        assert!(!ag.snapshot().complete);
        ac.write(
            b"trickle before STUN completes",
            Some(Duration::from_secs(1)),
        )
        .await
        .unwrap();
        let mut bytes = [0u8; 64];
        let n = bc
            .read(&mut bytes, Some(Duration::from_secs(1)))
            .await
            .unwrap();
        assert_eq!(&bytes[..n], b"trickle before STUN completes");
        assert_eq!(a.selected_route(), Some("Direct"));
        tokio::time::timeout(Duration::from_secs(8), async {
            while !ag.snapshot().complete {
                ag.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        ac.close().await.unwrap();
        bc.close().await.unwrap();
        a.close().await;
        b.close().await;
    }
    #[tokio::test]
    async fn independent_protocol_uses_real_ice_dtls_loopback() {
        let a = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
        let b = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
        let (ad, bd) = tokio::join!(a.description(), b.description());
        let ad = ad.unwrap();
        let bd = bd.unwrap();
        let (ac, bc) = tokio::join!(a.establish(&bd, true), b.establish(&ad, false));
        let ac = ac.unwrap();
        let bc = bc.unwrap();
        ac.write(b"EVPQ offline fixture", Some(Duration::from_secs(2)))
            .await
            .unwrap();
        let mut bytes = [0u8; 100];
        let n = bc
            .read(&mut bytes, Some(Duration::from_secs(2)))
            .await
            .unwrap();
        assert_eq!(&bytes[..n], b"EVPQ offline fixture");
        assert_eq!(a.selected_route(), Some("Direct"));
        let _ = ac.close().await;
        let _ = bc.close().await;
        a.close().await;
        b.close().await;
    }
    #[tokio::test]
    async fn p384_pinning_rejects_another_valid_p384_certificate() {
        let mut a = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
        let mut b = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
        let ai = crate::secure::Identity::generate();
        let bi = crate::secure::Identity::generate();
        let ci = crate::secure::Identity::generate();
        let ap = crate::secure::Peer::parse(&ai.public.to_string()).unwrap();
        a.secure(Some(&Arc::new(crate::signaling::Protection {
            identity: ai.into(),
            peer: ci.public,
        })))
        .unwrap();
        b.secure(Some(&Arc::new(crate::signaling::Protection {
            identity: bi.into(),
            peer: ap,
        })))
        .unwrap();
        let (ad, bd) = tokio::join!(a.description(), b.description());
        let (ad, bd) = (ad.unwrap(), bd.unwrap());
        let (ac, bc) = tokio::join!(a.establish(&bd, true), b.establish(&ad, false));
        assert!(ac.is_err());
        assert!(!ac.err().unwrap().is::<Unreachable>());
        if let Ok(c) = bc {
            let _ = c.close().await;
        }
        a.close().await;
        b.close().await;
    }
    #[test]
    fn turn_secrets_are_bounded_and_short_lived() {
        let t = Turn {
            username: "synthetic".into(),
            password: crate::signaling::session_id().unwrap(),
            expires: 3600,
        };
        assert!(t.validate(0).is_ok());
        assert!(t.validate(3540).is_err());
        assert!(t.validate(3600).is_err());
        let mut bad = t.clone();
        bad.expires = 86401;
        assert!(bad.validate(0).is_err());
        let mut bad = t.clone();
        bad.username.clear();
        assert!(bad.validate(0).is_err());
        let mut bad = t.clone();
        bad.password.clear();
        assert!(bad.validate(0).is_err());
        let mut bad = t.clone();
        bad.password = "x".repeat(1025);
        assert!(bad.validate(0).is_err());
    }
    #[tokio::test]
    async fn mismatched_authenticated_fingerprint_fails_without_route_retry_classification() {
        let a = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
        let b = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
        let (ad, bd) = tokio::join!(a.description(), b.description());
        let ad = ad.unwrap();
        let mut bd = bd.unwrap();
        bd.fingerprint[0] ^= 1;
        let (ac, bc) = tokio::join!(a.establish(&bd, true), b.establish(&ad, false));
        assert!(ac.is_err());
        assert!(!ac.err().unwrap().is::<Unreachable>());
        if let Ok(connection) = bc {
            let _ = connection.close().await;
        }
        a.close().await;
        b.close().await;
    }
}
