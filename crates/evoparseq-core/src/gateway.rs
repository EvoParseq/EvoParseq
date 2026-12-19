//! Optional UDP mapping for an already bound ICE host candidate. The ICE base
//! socket remains the sole reader. Router replies never establish a route.
use crate::candidate_exchange::Snapshot;
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{net::UdpSocket, sync::watch, time::timeout};
use webrtc_ice::candidate::{
    candidate_base::{unmarshal_candidate, CandidateBaseConfig},
    candidate_server_reflexive::CandidateServerReflexiveConfig,
    Candidate, CandidateType,
};
const TTL: u32 = 120;
const WAIT: Duration = Duration::from_millis(220);
#[derive(Clone, Copy, PartialEq)]
enum State {
    Gathering,
    Selected(SocketAddr),
    Stop,
}
pub(super) struct Control(watch::Sender<State>);
impl Control {
    pub fn new() -> Self {
        Self(watch::channel(State::Gathering).0)
    }
    pub fn selected(&self, local: SocketAddr, remote: SocketAddr) {
        let needed = matches!(remote,std::net::SocketAddr::V4(a) if super::public_v4(*a.ip()));
        self.0.send_replace(if needed {
            State::Selected(local)
        } else {
            State::Stop
        });
    }
    pub async fn stop(&self) {
        self.0.send_replace(State::Stop);
        let _ = timeout(Duration::from_millis(20), self.0.closed()).await;
    }
    pub fn start(&self, out: watch::Sender<Snapshot>, done: Arc<AtomicBool>) {
        let mut state = self.0.subscribe();
        tokio::spawn(async move {
            let mut candidates = out.subscribe();
            let started = *state.borrow() == State::Gathering;
            let pending = async {
                if !started {
                    return None;
                }
                let gateway = gateway().or_else(|| {
                    log::info!(target:crate::diagnostics::TARGET,"nat_gateway_stage=route outcome=no_eligible_private_gateway");
                    None
                })?;
                let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
                socket.connect((gateway, 5351)).await.ok()?;
                let SocketAddr::V4(source) = socket.local_addr().ok()? else {
                    return None;
                };
                if !source.ip().is_private() {
                    log::info!(target:crate::diagnostics::TARGET,"nat_gateway_stage=source outcome=non_private");
                    return None;
                }
                log::info!(target:crate::diagnostics::TARGET,"nat_gateway_stage=wait_ice_base");
                loop {
                    let base = base_address(&candidates.borrow_and_update(), *source.ip());
                    if let Some(base) = base {
                        let mut nonce = [0; 12];
                        getrandom::fill(&mut nonce).ok()?;
                        return Lease::open(socket, base, nonce).await;
                    }
                    candidates.changed().await.ok()?;
                }
            };
            let lease = tokio::select! {biased;
                _=state.changed()=>{log::info!(target:crate::diagnostics::TARGET,"nat_gateway_stage=cancelled");None},
                result=timeout(Duration::from_millis(800),pending)=>match result{
                    Ok(lease)=>lease,
                    Err(_)=>{log::info!(target:crate::diagnostics::TARGET,"nat_gateway_stage=budget_elapsed");None},
                }
            };
            let mut published = false;
            out.send_modify(|s| {
                if let Some(l) = &lease {
                    published = l.publish(s);
                }
                s.complete = done.swap(true, Ordering::AcqRel);
            });
            log::info!(target:crate::diagnostics::TARGET,"nat_gateway={} advertised={published}",lease.as_ref().map_or("unavailable",|l|l.kind()));
            if let Some(l) = lease.filter(|_| published) {
                l.maintain(&mut state).await;
            }
        });
    }
}
fn base_address(s: &Snapshot, ip: Ipv4Addr) -> Option<SocketAddrV4> {
    s.candidates.iter().find_map(|raw| {
        let c = unmarshal_candidate(raw).ok()?;
        let SocketAddr::V4(a) = c.addr() else {
            return None;
        };
        (c.candidate_type() == CandidateType::Host
            && c.network_type() == webrtc_ice::network_type::NetworkType::Udp4
            && *a.ip() == ip
            && a.port() >= 1024)
            .then_some(a)
    })
}
#[cfg(windows)]
fn gateway() -> Option<Ipv4Addr> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetBestRoute, MIB_IPFORWARDROW};
    let mut row = MIB_IPFORWARDROW::default();
    // Route lookup only. Do not send a discovery packet to an Internet address.
    if unsafe { GetBestRoute(u32::from_ne_bytes([1, 1, 1, 1]), 0, &mut row) } != 0
        || row.dwForwardMask != 0
    {
        return None;
    }
    let ip = Ipv4Addr::from(row.dwForwardNextHop.to_ne_bytes());
    ip.is_private().then_some(ip)
}
#[cfg(not(windows))]
fn gateway() -> Option<Ipv4Addr> {
    None
}

// Report only protocol categories. A response code is not proof of a lease.
fn reply_note(r: &[u8]) -> &'static str {
    match r {
        [0, 0 | 128, 0, 1, _, _, _, _] => "legacy_version",
        [0, 128 | 129, 0, 0, ..] | [2, 129, 0, 0, ..] => "success_code",
        [0, 128 | 129, 0, 2, ..] | [2, 129, 0, 2, ..] => "not_authorized",
        [0, 128 | 129, 0, 4, ..] | [2, 129, 0, 8, ..] => "no_resources",
        [2, 129, 0, 4, ..] => "unsupported_opcode",
        [2, 129, 0, 1, ..] => "unsupported_version",
        [0, 128 | 129, _, _, ..] | [2, 129, 0, _, ..] => "other_result",
        _ => "unknown_reply",
    }
}

struct Lease {
    socket: UdpSocket,
    base: SocketAddrV4,
    nonce: [u8; 12],
    pmp: bool,
    external: SocketAddrV4,
    expiry: tokio::time::Instant,
    armed: bool,
}
impl Lease {
    fn kind(&self) -> &'static str {
        if self.pmp {
            "nat-pmp"
        } else {
            "pcp"
        }
    }
    fn packet(&self, lifetime: u32) -> Vec<u8> {
        let port = self.base.port().to_be_bytes();
        if self.pmp {
            let mut p = vec![0, 1, 0, 0];
            p.extend(port);
            p.extend(if lifetime == 0 {
                [0, 0]
            } else {
                self.external.port().to_be_bytes()
            });
            p.extend(lifetime.to_be_bytes());
            return p;
        }
        let mut p = vec![2, 1, 0, 0];
        p.extend(lifetime.to_be_bytes());
        p.extend(self.base.ip().to_ipv6_mapped().octets());
        p.extend(self.nonce);
        p.extend([17, 0, 0, 0]);
        p.extend(port);
        p.extend(self.external.port().to_be_bytes());
        if self.external.ip().is_unspecified() {
            p.extend([0; 16]);
        } else {
            p.extend(self.external.ip().to_ipv6_mapped().octets());
        }
        p
    }
    fn parse(&self, r: &[u8]) -> Option<(SocketAddrV4, u32)> {
        let port = self.base.port().to_be_bytes();
        let (ip, p, t) = if self.pmp {
            if r.len() != 16 || r[..4] != [0, 129, 0, 0] || r[8..10] != port {
                return None;
            }
            (*self.external.ip(), 10, 12)
        } else {
            if r.len() != 60
                || r[..4] != [2, 129, 0, 0]
                || r[24..36] != self.nonce
                || r[36] != 17
                || r[40..42] != port
                || r[44..56] != [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255]
            {
                return None;
            }
            (Ipv4Addr::from(<[u8; 4]>::try_from(&r[56..60]).ok()?), 42, 4)
        };
        let external = SocketAddrV4::new(ip, u16::from_be_bytes([r[p], r[p + 1]]));
        let seconds = u32::from_be_bytes(r[t..t + 4].try_into().ok()?);
        (super::public_v4(ip) && external.port() >= 1024 && (30..=86400).contains(&seconds))
            .then_some((external, seconds))
    }
    async fn exchange(&self, p: &[u8]) -> Option<Vec<u8>> {
        let operation = match p {
            [0, 0] => "pmp_address",
            [0, 1, ..] => "pmp_map",
            _ => "pcp_map",
        };
        let result = timeout(WAIT, async {
            self.socket.send(p).await.map_err(|_| "send_error")?;
            let mut r = vec![0; 1101];
            let n = self
                .socket
                .recv(&mut r)
                .await
                .map_err(|_| "receive_error")?;
            r.truncate(n);
            Ok(r)
        })
        .await
        .unwrap_or(Err("timeout"));
        log::info!(target:crate::diagnostics::TARGET,"nat_gateway_stage={} outcome={}",operation,match &result { Ok(r)=>reply_note(r),Err(reason)=>*reason });
        result.ok()
    }
    async fn open(socket: UdpSocket, base: SocketAddrV4, nonce: [u8; 12]) -> Option<Self> {
        // Arm before awaiting the first send. Cancellation during either MAP
        // exchange drops this guard and requests deletion on the same socket.
        let mut l = Self {
            socket,
            base,
            nonce,
            pmp: false,
            external: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
            expiry: tokio::time::Instant::now(),
            armed: true,
        };
        let mut r = l.exchange(&l.packet(TTL)).await?;
        // Only a legacy gateway's explicit unsupported-version response permits downgrade.
        // RFC 6886 uses opcode zero. Some gateways set the response bit.
        if r.len() == 8 && matches!(r[..4], [0, 0 | 128, 0, 1]) {
            l.armed = false;
            let ip = l.exchange(&[0, 0]).await?;
            if ip.len() != 12 || ip[..4] != [0, 128, 0, 0] {
                return None;
            }
            let ip = Ipv4Addr::new(ip[8], ip[9], ip[10], ip[11]);
            if !super::public_v4(ip) {
                log::info!(target:crate::diagnostics::TARGET,"nat_gateway_stage=pmp_address outcome=non_public_mapping");
                return None;
            }
            l.external.set_ip(ip);
            l.pmp = true;
            l.armed = true;
            r = l.exchange(&l.packet(TTL)).await?;
        }
        let (external,seconds)=l.parse(&r).or_else(|| {
            log::info!(target:crate::diagnostics::TARGET,"nat_gateway_stage=validation protocol={} outcome=unusable_reply",l.kind());
            None
        })?;
        l.external = external;
        l.expiry = tokio::time::Instant::now() + Duration::from_secs(seconds.into());
        Some(l)
    }
    fn publish(&self, s: &mut Snapshot) -> bool {
        if s.complete || s.candidates.len() >= 32 {
            return false;
        }
        let Ok(c) = (CandidateServerReflexiveConfig {
            base_config: CandidateBaseConfig {
                network: "udp4".into(),
                address: self.external.ip().to_string(),
                port: self.external.port(),
                component: 1,
                ..Default::default()
            },
            rel_addr: self.base.ip().to_string(),
            rel_port: self.base.port(),
        })
        .new_candidate_server_reflexive() else {
            return false;
        };
        let raw = format!("{} epq-map {}", c.marshal(), self.kind());
        if s.candidates
            .iter()
            .any(|v| unmarshal_candidate(v).is_ok_and(|v| v.addr() == c.addr()))
            || s.candidates.iter().map(String::len).sum::<usize>() + raw.len() > 12288
        {
            return false;
        }
        s.candidates.push(raw);
        true
    }
    async fn maintain(mut self, state: &mut watch::Receiver<State>) {
        let mut expiry = self.expiry;
        let mut failures = 0;
        loop {
            match *state.borrow_and_update() {
                State::Stop => return,
                State::Selected(a) if a != SocketAddr::V4(self.base) => return,
                _ => {}
            }
            // Renew halfway through the remaining lifetime. Losing one reply
            // must not delete the live mapping. Bound retries even on a dead gateway.
            let remaining = expiry.saturating_duration_since(tokio::time::Instant::now());
            if failures >= 3 || remaining < Duration::from_secs(2) {
                log::info!(target:crate::diagnostics::TARGET,"nat_gateway_renew=unconfirmed");
                tokio::select! {
                    _=tokio::time::sleep(remaining)=>self.armed=false,
                    _=state.changed()=>{}
                }
                return;
            }
            let packet = self.packet(TTL);
            let renew = async {
                tokio::time::sleep(remaining / 2).await;
                self.exchange(&packet).await
            };
            let reply = tokio::select! {
                changed=state.changed()=> {
                    if changed.is_err(){return}
                    continue;
                },
                result=renew=>result,
            };
            let Some((addr, ttl)) = reply.and_then(|r| self.parse(&r)) else {
                failures += 1;
                continue;
            };
            if addr != self.external {
                log::info!(target:crate::diagnostics::TARGET,"nat_gateway_renew=endpoint_changed");
                self.external = addr;
                return;
            }
            expiry = tokio::time::Instant::now() + Duration::from_secs(ttl.into());
            failures = 0;
        }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if self.armed {
            let sent = self.socket.try_send(&self.packet(0)).is_ok();
            log::info!(target:crate::diagnostics::TARGET,"nat_gateway_delete_sent={sent}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn router_notes_are_categories_only() {
        for (r, expected) in [
            (&[0, 128, 0, 1, 0, 0, 0, 5][..], "legacy_version"),
            (&[0, 129, 0, 0], "success_code"),
            (&[2, 129, 0, 0], "success_code"),
            (&[0, 128, 0, 2], "not_authorized"),
            (&[2, 129, 0, 2], "not_authorized"),
            (&[0, 129, 0, 4], "no_resources"),
            (&[2, 129, 0, 8], "no_resources"),
            (&[2, 129, 0, 4], "unsupported_opcode"),
            (&[2, 129, 0, 1], "unsupported_version"),
            (&[2, 129, 0, 64], "other_result"),
            (&[0, 129, 0, 3], "other_result"),
            (&[1, 2], "unknown_reply"),
        ] {
            assert_eq!(reply_note(r), expected);
        }
    }

    async fn sockets() -> (UdpSocket, UdpSocket) {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        a.connect(b.local_addr().unwrap()).await.unwrap();
        b.connect(a.local_addr().unwrap()).await.unwrap();
        (a, b)
    }
    async fn packet(s: &UdpSocket) -> Vec<u8> {
        let mut buf = vec![0; 128];
        let n = timeout(Duration::from_secs(2), s.recv(&mut buf))
            .await
            .expect("timed out waiting for the expected router datagram")
            .expect("could not receive the router datagram");
        buf.truncate(n);
        buf
    }
    #[tokio::test]
    async fn router_round_trip_and_teardown() {
        for legacy in [false, true] {
            let (a, b) = sockets().await;
            let base = "192.168.3.8:45454".parse().unwrap();
            let router = async {
                let mut r = packet(&b).await;
                assert_eq!(r.len(), 60);
                assert_eq!(&r[24..36], &[7; 12]);
                if legacy {
                    b.send(&[0, 0, 0, 1, 0, 0, 0, 5]).await.unwrap();
                    assert_eq!(packet(&b).await, [0, 0]);
                    b.send(&[0, 128, 0, 0, 0, 0, 0, 5, 11, 12, 13, 14])
                        .await
                        .unwrap();
                    let p = packet(&b).await;
                    assert_eq!(p.len(), 12);
                    r = vec![0, 129, 0, 0, 0, 0, 0, 6];
                    r.extend_from_slice(&p[4..]);
                    r[10..12].copy_from_slice(&45000u16.to_be_bytes());
                } else {
                    r[1] = 129;
                    r[42..44].copy_from_slice(&45000u16.to_be_bytes());
                    r[44..]
                        .copy_from_slice(&Ipv4Addr::new(11, 12, 13, 14).to_ipv6_mapped().octets());
                }
                b.send(&r).await.unwrap();
                r
            };
            let (lease, reply) = tokio::join!(Lease::open(a, base, [7; 12]), router);
            let l = lease.unwrap();
            assert_eq!(l.pmp, legacy);
            assert_eq!(l.external.port(), 45000);
            for i in [3, if legacy { 8 } else { 24 }, if legacy { 9 } else { 40 }] {
                let mut bad = reply.clone();
                bad[i] ^= 1;
                assert!(l.parse(&bad).is_none());
            }
            assert!(l.parse(&reply[1..]).is_none());
            let mut s = Snapshot::default();
            assert!(l.publish(&mut s));
            assert!(!l.publish(&mut s));
            s.validate().unwrap();
            assert!(s.candidates[0].ends_with(l.kind()));
            let (tx, mut rx) = watch::channel(State::Gathering);
            tx.send_replace(State::Selected("192.168.3.8:40000".parse().unwrap()));
            l.maintain(&mut rx).await;
            let deletion = packet(&b).await;
            let i = if legacy { 8 } else { 4 };
            assert_eq!(&deletion[i..i + 4], &[0; 4]);
        }
    }
    #[tokio::test]
    async fn cancellation_while_waiting_for_router_sends_matching_delete() {
        let (a, b) = sockets().await;
        let request = tokio::select! {
            _=Lease::open(a,"192.168.3.8:45454".parse().unwrap(),[9;12])=>panic!("router has not replied"),
            p=packet(&b)=>p
        };
        let mut expected = request;
        expected[4..8].fill(0);
        let mut deletion = [0; 128];
        let n=timeout(Duration::from_secs(2), b.recv(&mut deletion)).await
            .expect("cancelling an in-flight PCP MAP did not send a lifetime-zero delete within 2 seconds")
            .expect("fixture could not receive the PCP delete after cancellation");
        assert_eq!(
            &deletion[..n],
            expected.as_slice(),
            "PCP delete must preserve the original nonce, protocol and internal port"
        );
    }
    #[tokio::test]
    async fn lost_renewal_is_retried_without_deleting_live_mapping() {
        let (a, b) = sockets().await;
        let base = "192.168.3.8:45454".parse().unwrap();
        let lease = Lease {
            socket: a,
            base,
            nonce: [3; 12],
            pmp: false,
            external: "11.12.13.14:45555".parse().unwrap(),
            expiry: tokio::time::Instant::now() + Duration::from_secs(6),
            armed: true,
        };
        let (tx, mut rx) = watch::channel(State::Selected(SocketAddr::V4(base)));
        let mut response = lease.packet(TTL);
        response[1] = 129;
        let worker = tokio::spawn(async move {
            lease.maintain(&mut rx).await;
        });
        let mut first = [0; 60];
        let size = timeout(Duration::from_secs(6), b.recv(&mut first))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(size, 60);
        let mut retry = [0; 60];
        let n = timeout(Duration::from_secs(4), b.recv(&mut retry))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, size);
        assert_eq!(first, retry);
        b.send(&response).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!worker.is_finished());
        tx.send_replace(State::Stop);
        worker.await.unwrap();
        assert_eq!(&packet(&b).await[4..8], &[0; 4]);
    }
    #[tokio::test]
    async fn no_downgrade_on_denial() {
        let (a, b) = sockets().await;
        let (lease, ()) = tokio::join!(
            Lease::open(a, "192.168.1.4:54321".parse().unwrap(), [1; 12]),
            async {
                packet(&b).await;
                b.send(&[2, 129, 0, 2, 0, 0, 0, 0]).await.unwrap();
            }
        );
        assert!(lease.is_none());
        assert_eq!(packet(&b).await[0], 2);
        let c = Control::new();
        c.selected(
            "127.0.0.1:1234".parse().unwrap(),
            "192.168.1.1:1234".parse().unwrap(),
        );
        let (tx, mut rx) = watch::channel(Snapshot::default());
        c.start(tx, Arc::new(AtomicBool::new(true)));
        rx.changed().await.unwrap();
        assert!(rx.borrow().complete);
        c.stop().await;
    }
    #[test]
    fn match_only_the_bound_base() {
        let s = Snapshot {
            candidates: vec!["f 1 udp 123 192.168.1.4 54321 typ host".into()],
            complete: false,
        };
        assert_eq!(
            base_address(&s, Ipv4Addr::new(192, 168, 1, 4))
                .unwrap()
                .port(),
            54321
        );
        assert!(base_address(&s, Ipv4Addr::LOCALHOST).is_none());
    }
}
