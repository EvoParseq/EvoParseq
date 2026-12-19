use super::*;
use crate::route::{Attempt, Failure, Mode, Plan};
use webrtc_ice::agent::mapping_evidence;
use webrtc_ice::candidate::{candidate_base::unmarshal_candidate, Candidate};

#[tokio::test]
async fn paired_ice_dtls_window() {
    use super::super::Endpoint;
    use crate::{secure::Identity, signaling::Protection};
    use std::sync::{atomic::Ordering, Arc};
    let mut a = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
    let mut b = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
    let ai = Identity::generate();
    let bi = Identity::generate();
    let peer = crate::secure::Peer::parse(&ai.public.to_string()).unwrap();
    let other = crate::secure::Peer::parse(&bi.public.to_string()).unwrap();
    a.secure(Some(&Arc::new(Protection {
        identity: ai.into(),
        peer: other,
    })))
    .unwrap();
    b.secure(Some(&Arc::new(Protection {
        identity: bi.into(),
        peer,
    })))
    .unwrap();
    // Exercise the real Nostr candidate metadata path without external STUN.
    a.probe_available.store(true, Ordering::Relaxed);
    b.probe_available.store(true, Ordering::Relaxed);
    let mut ga = a.start_gathering().unwrap();
    let mut gb = b.start_gathering().unwrap();
    let mut ad = ga.initial(&a).await.unwrap();
    let mut bd = gb.initial(&b).await.unwrap();
    ga.ready(&a, &mut ad, None);
    gb.ready(&b, &mut bd, Some((&ad.candidates, Instant::now())));
    assert!(ga.snapshot().candidates.starts_with(&ad.candidates));
    assert!(gb.snapshot().candidates.starts_with(&bd.candidates));
    let learn_a = ga.coordinate(&a, &ad.candidates, &bd);
    let learn_b = gb.coordinate(&b, &bd.candidates, &ad);
    let start = Instant::now();
    let (ac, bc) = tokio::join!(a.establish(&bd, false), b.establish(&ad, true));
    let (ac, bc) = (ac.unwrap(), bc.unwrap());
    a.require_receiver_route(Attempt::Direct).unwrap();
    b.require_receiver_route(Attempt::Direct).unwrap();
    learn_a(&a);
    learn_b(&b);
    println!(
        "NAT-LOOPBACK paired_direct ice_dtls_us={}",
        start.elapsed().as_micros()
    );
    let _ = ac.close().await;
    let _ = bc.close().await;
    a.close().await;
    b.close().await;
}

// Exercise address translation and endpoint-dependent filtering with real
// ICE packets. Bind only loopback, and forward exclusively between the two
// fixture sockets. No public STUN, credentials, DNS or system NAT rules.
#[tokio::test]
async fn translated_pair_with_outbound_filters() {
    use super::super::{Agent, AgentConfig, CandidateType, Certificate, Endpoint, NetworkType};
    use std::{net::IpAddr, sync::Arc};
    use tokio::net::UdpSocket;

    async fn side() -> Endpoint {
        let agent = Agent::new(AgentConfig {
            candidate_types: vec![CandidateType::Host],
            network_types: vec![NetworkType::Udp4],
            include_loopback: true,
            ip_filter: Arc::new(Some(Box::new(|ip: IpAddr| ip.is_loopback()))),
            ..Default::default()
        })
        .await
        .unwrap();
        Endpoint {
            agent,
            gateway: None,
            remote_mapping: Default::default(),
            probe_available: false.into(),
            peer_p384: None,
            certificate: Certificate::generate_self_signed(vec!["fixture.invalid".into()]).unwrap(),
        }
    }

    let a = side().await;
    let b = side().await;
    let mut ad = a.description().await.unwrap();
    let mut bd = b.description().await.unwrap();
    let inside = |s: &str| unmarshal_candidate(s).unwrap().addr();
    let left = inside(&ad.candidates[0]);
    let right = inside(&bd.candidates[0]);
    assert!(left.ip().is_loopback() && right.ip().is_loopback());
    let x = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let y = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mapped = |s: &UdpSocket| {
        vec![format!(
            "a 1 udp 123 127.0.0.1 {} typ srflx raddr 0.0.0.0 rport 1234 epq-sync 1 epq-step 0",
            s.local_addr().unwrap().port()
        )]
    };
    ad.candidates = mapped(&x);
    bd.candidates = mapped(&y);
    let (mut dropped, mut to_left, mut to_right) = (0u32, 0u32, 0u32);
    let start = Instant::now();
    let (ac, bc) = {
        let forward = async {
            let (mut l, mut r) = (false, false);
            let mut first = [0; 4096];
            let mut second = [0; 4096];
            loop {
                tokio::select! {
                    event=x.recv_from(&mut first)=>{
                        let (n,from)=event.unwrap();
                        assert_eq!(from,right);
                        r=true;
                        if l {
                            assert_eq!(y.send_to(&first[..n],left).await.unwrap(),n);
                            to_left+=1;
                        } else {dropped+=1;}
                    }
                    event=y.recv_from(&mut second)=>{
                        let (n,from)=event.unwrap();
                        assert_eq!(from,left);
                        l=true;
                        if r {
                            assert_eq!(x.send_to(&second[..n],right).await.unwrap(),n);
                            to_right+=1;
                        } else {dropped+=1;}
                    }
                }
            }
        };
        tokio::select! {
            _=forward=>unreachable!(),
            pair=async{tokio::join!(a.establish(&bd,false),b.establish(&ad,true))}=>pair,
        }
    };
    let (ac, bc) = (ac.unwrap(), bc.unwrap());
    assert!(dropped > 0 && to_left > 0 && to_right > 0);
    for side in [&a, &b] {
        side.require_receiver_route(Attempt::Direct).unwrap();
        let pair = side.agent.get_selected_candidate_pair().unwrap();
        assert!(pair.remote.measured_socket());
        let (_, responses, rtt) = pair.check_evidence();
        assert!(responses > 0 && rtt.is_some());
        assert!(!side.report_selection(Attempt::Direct).unwrap().predicted);
    }
    println!(
        "NAT-LOOPBACK translated_filtered ice_dtls_us={} dropped={dropped} to_left={to_left} to_right={to_right}",
        start.elapsed().as_micros()
    );
    let _ = ac.close().await;
    let _ = bc.close().await;
    a.close().await;
    b.close().await;
}

fn host(ip: &str) -> Vec<String> {
    vec![format!("a 1 udp 123 {ip} 40000 typ host")]
}

fn exchange(start: Instant, out: u64, back: u64) -> (Window, ProbeSchedule, ProbeSchedule) {
    let mut offer = host("10.0.0.1");
    let mut answer = host("10.0.0.2");
    let mut a = Window::default();
    let mut b = Window::default();
    a.prepare(&mut offer, None, start);
    let received = start + Duration::from_millis(out);
    let sent = received + Duration::from_millis(27);
    b.prepare(&mut answer, Some((&offer, received)), sent);
    let mut snapshot = host("10.0.0.2");
    b.decorate(&mut snapshot);
    assert_eq!(snapshot, answer);
    assert_eq!(unmarshal_candidate(&snapshot[0]).unwrap().port(), 40000);
    let c = b.schedule(&answer, &offer, b"host", sent);
    let h = a.schedule(
        &offer,
        &answer,
        b"client",
        sent + Duration::from_millis(back),
    );
    (a, h, c)
}

#[test]
fn legacy_stale_and_invalid_timing_leave_ordinary_ice_alone() {
    let now = Instant::now();
    let mut w = Window::default();
    let mut local = host("10.0.0.1");
    let mut remote = host("10.0.0.2");
    w.prepare(&mut local, Some((&remote, now)), now);
    assert!(w.schedule(&local, &remote, b"x", now).retry.is_none());
    w.prepare(&mut local, None, now);
    for marker in ["", " epq-ready malformed", " epq-ready 999"] {
        remote = host("10.0.0.2");
        remote[0].push_str(marker);
        let old = w.schedule(&local, &remote, b"x", now);
        assert!(old.retry.is_none() && old.eligible(now, 1));
    }
    w.prepare(&mut host("10.0.0.3"), Some((&host("10.0.0.4"), now)), now);
    assert!(w.tag.is_empty() && w.sent.is_none() && w.scope.is_none());
    let (_, late, _) = exchange(now, 620, 630);
    assert!(late.retry.is_none());
    assert!(!late.eligible(now + Duration::from_millis(1300), 0));
    let mut relay = vec!["a 1 udp 123 10.1.1.1 40000 typ relay".to_owned()];
    w.decorate(&mut relay);
    assert!(relay[0].ends_with("relay"));
}

#[test]
fn learning_is_bounded_scoped_and_only_reorders() {
    let now = Instant::now();
    let mut h = History(Vec::new());
    for i in 0..=32 {
        h.put([i; 32], (false, 2), now);
    }
    assert_eq!(h.0.len(), 32);
    assert_eq!(h.get([0; 32], now), None);
    h.put([1; 32], (true, 1), now);
    assert_eq!(h.get([1; 32], now), Some((true, 1)));
    assert_eq!(h.get([1; 32], now + TTL), None);
    let (a, _, _) = exchange(now, 30, 30);
    a.remember(false, 0, false);
    a.remember(true, 2, false);
    let (_, learned, _) = exchange(now, 30, 30);
    assert_eq!(learned.order(true, 2, false), 0);
    assert_ne!(learned.order(false, 0, false), 0);
    assert!(!learned.eligible(now, 2));
    let mut other = a.clone();
    other.schedule(
        &host("10.2.0.1"),
        &["a 1 udp 123 10.0.0.2 40000 typ host epq-ready 0".into()],
        b"client",
        now,
    );
    assert_ne!(other.scope, a.scope);
}

#[test]
fn fixed_anchor_is_a_real_candidate_and_never_predicted() {
    let raw =
        "a 1 udp 123 11.12.13.14 40000 typ srflx raddr 0.0.0.0 rport 1234 epq-sync 1 epq-step 0";
    let c = unmarshal_candidate(raw).unwrap();
    assert!(c.measured_socket() && !c.is_probe());
    assert!(super::super::predicted_ports(c.addr(), raw).is_empty());
    let schedule = ProbeSchedule::default();
    assert!(schedule.order(false, 0, true) < schedule.order(true, 1, false));
}

// A deterministic model of the second wave, not a public Internet success
// rate. Sweep relay asymmetry and allocator lifetimes against identical inputs.
#[test]
fn nat_topology_matrix() {
    let start = Instant::now();
    let mut samples = 0;
    let mut before = 0;
    let mut after = 0;
    let mut worst = 0;
    for out in [10u64, 50, 100, 200, 300] {
        for back in [10u64, 50, 100, 200, 300] {
            let (_, h, c) = exchange(start, out, back);
            let host = h.retry.unwrap();
            let client = c.retry.unwrap();
            let skew = host
                .max(client)
                .duration_since(host.min(client))
                .as_millis() as u64;
            worst = worst.max(skew);
            assert!(h.eligible(start, 0));
            assert!(!h.eligible(host - Duration::from_millis(1), 1));
            assert!(h.eligible(host, 1));
            assert!(!h.eligible(host, 2));
            for lifetime in [40, 80, 150, 300] {
                samples += 1;
                // Two local timers with the same interval retain the answer transit skew.
                before += u32::from(back < lifetime);
                after += u32::from(skew < lifetime);
            }
        }
    }
    assert!(after >= before);
    println!("NAT-MODEL timing cases={samples} baseline_overlap={before} coordinated_overlap={after} max_skew_ms={worst}");
    for (name, ports, kind, actual) in [
        ("stable", [40500u16; 3], "stable", 40500),
        ("symmetric", [40500, 40502, 40504], "sequential", 40506),
        ("random", [40500, 47561, 52981], "inconsistent_step", 60001),
        ("nested", [40500, 40501, 40502], "sequential", 53120),
    ] {
        let samples = ports.map(|p| std::net::SocketAddr::from(([11, 12, 13, 14], p)));
        assert_eq!(mapping_evidence(samples), kind);
        let step = webrtc_ice::agent::mapping_step(samples);
        let raw = format!(" epq-sync 1 epq-step {}", step.unwrap_or(0));
        let targets = super::super::predicted_ports(samples[2], &raw);
        assert!(targets.len() <= 3);
        let hit = actual == ports[2] || targets.contains(&actual);
        assert_eq!(hit, matches!(name, "stable" | "symmetric"));
        println!(
            "NAT-MODEL {name} mapping={kind} predictions={} tuple_hit={hit}",
            targets.len()
        );
    }
    for (name, reachable) in [("LAN", true), ("IPv6", true), ("UDP-blocked", false)] {
        let mut plan = Plan::new(Mode::Automatic, true).unwrap();
        assert_eq!(plan.current(), Some(Attempt::Direct));
        if reachable {
            plan.selected(Attempt::Direct).unwrap();
            assert!(plan.failed(Failure::Closed).is_none());
        } else {
            for next in [Attempt::TurnUdp, Attempt::TurnTcp, Attempt::TurnTls] {
                assert_eq!(plan.failed(Failure::Unreachable), Some(next));
            }
        }
        println!("NAT-MODEL {name} route_policy=ok");
    }
}
