//! Isolated, real TLS/WebSocket relays. No public writes, profiles or credentials.
use super::*;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::sync::{Arc, Mutex};
use tokio::{net::TcpListener, sync::broadcast, task::JoinHandle};

#[derive(Default)]
struct Store {
    events: Vec<Event>,
    reject: bool,
    limited: bool,
    closed: bool,
    offline: bool,
    stall_catalogue: bool,
    catalogue_waiting: bool,
    ack_delay: Duration,
    early_replies: Vec<Event>,
    connections: usize,
    probe_delay: Duration,
    list_delay: Duration,
    list_queries: usize,
    close_after_ack: bool,
    deny_peer_lists: bool,
}
#[tokio::test]
async fn completed_sender_fanout_is_collected_while_waiting_for_a_signal() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a.clone(), b.public_key(), "collect-idle").await;
    am.cache.peer = Some(policy::announce(&b, &f.urls[2..], unix_seconds().unwrap() + 5).unwrap());
    am.peer_observed = true;
    f.stores[2].lock().unwrap().ack_delay = Duration::from_millis(200);
    am.send(&Signal::new(session_id().unwrap(), Body::Reject).unwrap())
        .await
        .unwrap();
    assert!(!am.publications.is_empty());
    let signal = Signal::new(session_id().unwrap(), Body::Unavailable).unwrap();
    let event = seal(&b, a.public_key(), &signal).unwrap();
    let (_, reply) = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(400)).await;
                f.buses[0].send(event).unwrap();
            },
            am.receive(Some(&signal.session))
        )
    })
    .await
    .unwrap();
    assert_eq!(reply.unwrap().session, signal.session);
    assert!(
        am.publications.is_empty(),
        "idle receiver retained completed sockets instead of releasing losing fanout"
    );
    assert_eq!(am.outbound.as_ref().unwrap().0, f.urls[3]);
}

#[tokio::test]
async fn non_anchor_only_inbox_refreshes_a_peer_list_after_remote_pool_rotation() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a, b.public_key(), "no-anchor").await;
    am.measure(vec![f.urls[3].clone()]).await;
    am.healthy.retain(|url, _| url == &f.urls[3]);
    am.replace().await.unwrap();
    assert_eq!(am.active_urls(), [f.urls[3].clone()]);
    let now = unix_seconds().unwrap();
    am.cache.peer = Some(policy::announce(&b, &[f.urls[2].clone()], now + 5).unwrap());
    am.peer_observed = true;
    let updated = policy::announce(&b, &[f.urls[0].clone()], now + 6).unwrap();
    for url in &f.urls[..2] {
        publish(&f.network, url, &updated).await.unwrap();
    }
    assert_eq!(am.destinations().await.unwrap(), [f.urls[0].clone()]);
    assert_eq!(am.cache.peer.as_ref().unwrap().id, updated.id);
}

#[tokio::test]
async fn automatic_relay_tls_socket_has_nodelay_before_protocol_io() {
    let f = Fixture::new(3).await;
    let socket = f.network.open(&f.urls[0]).await.unwrap();
    let tokio_tungstenite::MaybeTlsStream::Rustls(stream) = socket.get_ref() else {
        panic!("expected actual TLS socket")
    };
    assert!(stream.get_ref().0.nodelay().unwrap());
}

#[tokio::test]
async fn fast_recipient_socket_wins_reuse_even_when_the_first_listed_relay_is_slow() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a, b.public_key(), "winning-outbound").await;
    am.cache.peer = Some(policy::announce(&b, &f.urls[2..], unix_seconds().unwrap() + 5).unwrap());
    am.peer_observed = true;
    f.stores[2].lock().unwrap().ack_delay = Duration::from_secs(3);
    tokio::time::timeout(Duration::from_secs(1), async {
        for _ in 0..2 {
            am.send(&Signal::new(session_id().unwrap(), Body::Reject).unwrap())
                .await
                .unwrap();
            assert_eq!(am.outbound.as_ref().unwrap().0, f.urls[3]);
        }
    })
    .await
    .expect("slow first-listed recipient defeated first-ACK progress");
    assert_eq!(f.stores[3].lock().unwrap().connections, 1);
    tokio::time::sleep(Duration::from_millis(3100)).await;
    am.collect_publications();
    assert_eq!(am.outbound.as_ref().unwrap().0, f.urls[3]);
}

#[tokio::test]
async fn missed_offer_restarts_with_an_authenticated_fresh_session() {
    let f = Fixture::new(3).await;
    let host = Keys::generate();
    let client = Keys::generate();
    let mut hm = Inbox::Automatic(Box::new(
        f.inbox(host.clone(), client.public_key(), "retry-h").await,
    ));
    let mut cm = Inbox::Automatic(Box::new(
        f.inbox(client, host.public_key(), "retry-c").await,
    ));
    let id = session_id().unwrap();
    let (result, response) = tokio::join!(
        async {
            let request = crate::session::await_request(&mut hm).await?;
            assert_ne!(request.session, id);
            hm.send(&Signal::new(request.session, Body::Unavailable)?)
                .await
        },
        cm.retry_offer(
            &id,
            0,
            crate::config::Video::default().into(),
            Duration::from_millis(10)
        )
    );
    result.unwrap();
    let response = response.unwrap();
    assert_ne!(response.session, id);
    assert!(matches!(response.body, Body::Unavailable));
}
#[tokio::test]
async fn limited_relay_is_skipped_and_new_signed_inbox_receives_retry() {
    let f = Fixture::new(4).await;
    let b = Keys::generate();
    let mut am = f.inbox(Keys::generate(), b.public_key(), "limited").await;
    let now = unix_seconds().unwrap();
    let old = vec![f.urls[3].clone()];
    am.cache.peer = Some(policy::announce(&b, &old, now).unwrap());
    let fresh = policy::announce(&b, &[f.urls[2].clone()], now + 1).unwrap();
    publish(&f.network, &f.urls[0], &fresh).await.unwrap();
    f.stores[3].lock().unwrap().limited = true;
    let signal = Signal::new(
        session_id().unwrap(),
        Body::Connect {
            host_instance: session_id().unwrap(),
            route: 0,
            stream: crate::config::Video::default().into(),
        },
    )
    .unwrap();
    am.send_to(old.clone(), &signal).await.unwrap();
    assert_eq!(am.cache.peer.as_ref().unwrap().id, fresh.id);
    let mut urls = f.urls.clone();
    am.filter_writes(&mut urls);
    assert_eq!(urls, f.urls[..3]);
    am.write_pause.insert(old[0].clone(), Instant::now());
    let mut urls = old.clone();
    am.filter_writes(&mut urls);
    assert_eq!(urls, old);
    assert!(!rate_limited(&[
        json!("OK"),
        json!("id"),
        json!(true),
        json!("rate-limited: ignored")
    ]));
}
#[tokio::test]
async fn recipient_only_socket_is_reused_and_closed_socket_reconnects_without_retrying_rejection() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a, b.public_key(), "outbound-a").await;
    let list = policy::announce(&b, &[f.urls[3].clone()], unix_seconds().unwrap() + 5).unwrap();
    am.cache.peer = Some(list);
    am.peer_observed = true;
    let before = f.stores[3].lock().unwrap().connections;
    for _ in 0..3 {
        am.send(&Signal::new(session_id().unwrap(), Body::Reject).unwrap())
            .await
            .unwrap();
    }
    assert_eq!(f.stores[3].lock().unwrap().connections, before + 1);
    assert_eq!(f.stores[3].lock().unwrap().events.len(), 3);
    f.stores[3].lock().unwrap().reject = true;
    assert!(am
        .send(&Signal::new(session_id().unwrap(), Body::Reject).unwrap())
        .await
        .is_err());
    assert_eq!(
        f.stores[3].lock().unwrap().connections,
        before + 1,
        "negative ACK must not cause another attempt"
    );
    f.stores[3].lock().unwrap().reject = false;
    f.stores[3].lock().unwrap().close_after_ack = true;
    for _ in 0..2 {
        am.send(&Signal::new(session_id().unwrap(), Body::Reject).unwrap())
            .await
            .unwrap();
    }
    assert_eq!(f.stores[3].lock().unwrap().connections, before + 3);
    assert_eq!(f.stores[3].lock().unwrap().events.len(), 5);
    // Expired or no-longer-listed sockets cannot supply the next ACK.
    am.outbound.as_mut().unwrap().2 = Instant::now() - HEALTH_INTERVAL;
    am.send(&Signal::new(session_id().unwrap(), Body::Reject).unwrap())
        .await
        .unwrap();
    assert_eq!(f.stores[3].lock().unwrap().connections, before + 4);
    am.cache.peer =
        Some(policy::announce(&b, &[f.urls[2].clone()], unix_seconds().unwrap() + 6).unwrap());
    am.send(&Signal::new(session_id().unwrap(), Body::Reject).unwrap())
        .await
        .unwrap();
    assert_eq!(
        f.stores[2]
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|event| event.kind == Kind::GiftWrap)
            .count(),
        1
    );
    assert_eq!(f.stores[3].lock().unwrap().connections, before + 4);
}

#[tokio::test]
async fn denied_persistent_metadata_subscription_falls_back_to_signed_queries() {
    let f = Fixture::new(3).await;
    for store in &f.stores[..2] {
        store.lock().unwrap().deny_peer_lists = true;
    }
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a, b.public_key(), "denied-a").await;
    let _bm = f.inbox(b, am.mailbox.keys.public_key(), "denied-b").await;
    assert!(!am.destinations().await.unwrap().is_empty());
    assert!(am.mailbox.peer_subscriptions.iter().all(|live| !live));
    assert!(am.mailbox.live.iter().all(|live| *live));
    assert!(f
        .stores
        .iter()
        .any(|store| store.lock().unwrap().list_queries > 0));
}

#[tokio::test]
async fn persistent_metadata_rejects_bad_signatures_and_optional_probe_budget_is_bounded() {
    let f = Fixture::new(3).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a, b.public_key(), "validation-a").await;
    let now = unix_seconds().unwrap();
    let valid = policy::announce(&b, &[f.urls[0].clone()], now).unwrap();
    let mut invalid = serde_json::to_value(&valid).unwrap();
    invalid["content"] = json!("tampered");
    for payload in [
        json!(["EOSE", PEER_LIST_SUBSCRIPTION]),
        json!(["EVENT", PEER_LIST_SUBSCRIPTION, {}]),
        json!(["EVENT", PEER_LIST_SUBSCRIPTION, invalid]),
        json!([
            "EVENT",
            PEER_LIST_SUBSCRIPTION,
            policy::announce(&Keys::generate(), &[f.urls[0].clone()], now).unwrap()
        ]),
    ] {
        am.observe_control(payload.as_array().unwrap());
        assert!(!am.peer_observed);
    }
    am.observe_control(
        json!(["EVENT", PEER_LIST_SUBSCRIPTION, valid])
            .as_array()
            .unwrap(),
    );
    assert!(am.peer_observed);
    assert!(am.queue_discovery("invalid").is_err());
    while am.publications.len() < MAX_PUBLICATIONS {
        am.publications.spawn(std::future::pending::<Publication>());
    }
    am.queue_discovery(&session_id().unwrap()).unwrap();
    assert_eq!(am.publications.len(), MAX_PUBLICATIONS);
}

#[tokio::test]
async fn live_signed_list_reuse_avoids_requeries_and_observes_updates_and_revocation() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a.clone(), b.public_key(), "subscribe-a").await;
    let mut bm = f.inbox(b.clone(), a.public_key(), "subscribe-b").await;
    for store in &f.stores[..2] {
        store.lock().unwrap().list_delay = Duration::from_secs(3);
    }
    tokio::time::timeout(Duration::from_secs(1), async {
        for _ in 0..3 {
            let signal = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
            bm.send(&signal).await.unwrap();
            assert_eq!(
                am.receive(Some(&signal.session)).await.unwrap().session,
                signal.session
            );
            am.send(&signal).await.unwrap();
            assert_eq!(
                bm.receive(Some(&signal.session)).await.unwrap().session,
                signal.session
            );
        }
    })
    .await
    .expect("per-message metadata queries held up live signaling");
    assert!(f
        .stores
        .iter()
        .all(|store| store.lock().unwrap().list_queries == 0));
    let now = unix_seconds().unwrap();
    let updated = policy::announce(&b, &[f.urls[3].clone()], now + 5).unwrap();
    let empty = EventBuilder::new(Kind::RelayList, "")
        .custom_created_at(Timestamp::from(now + 6))
        .finalize(&b)
        .unwrap();
    for event in [&updated, &empty] {
        publish(&f.network, &f.urls[0], event).await.unwrap();
        let signal = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
        publish(
            &f.network,
            &f.urls[0],
            &seal(&b, a.public_key(), &signal).unwrap(),
        )
        .await
        .unwrap();
        am.receive(Some(&signal.session)).await.unwrap();
        assert_eq!(am.cache.peer.as_ref().unwrap().id, event.id);
        if event.id == updated.id {
            assert_eq!(am.destinations().await.unwrap(), [f.urls[3].clone()]);
        } else {
            assert!(am.destinations().await.is_err());
        }
    }
    assert!(f
        .stores
        .iter()
        .all(|store| store.lock().unwrap().list_queries == 0));
}

#[tokio::test]
async fn queued_liveness_probe_does_not_delay_an_already_in_flight_offer() {
    let f = Fixture::new(3).await;
    let host = Keys::generate();
    let client = Keys::generate();
    let _hm = f
        .inbox(host.clone(), client.public_key(), "slow-probe-host")
        .await;
    let mut cm = Inbox::Automatic(Box::new(
        f.inbox(client.clone(), host.public_key(), "slow-probe-client")
            .await,
    ));
    let id = session_id().unwrap();
    for store in &f.stores[..2] {
        store.lock().unwrap().ack_delay = Duration::from_secs(3);
    }
    let event = seal(
        &host,
        client.public_key(),
        &Signal::new(id.clone(), Body::Unavailable).unwrap(),
    )
    .unwrap();
    let (_, reply) = tokio::time::timeout(Duration::from_millis(1800), async {
        tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(950)).await;
                f.buses[0].send(event).unwrap();
            },
            cm.offer(&id, 0, crate::config::Video::default())
        )
    })
    .await
    .expect("optional discovery publication blocked the original reply");
    assert!(matches!(reply.unwrap().body, Body::Unavailable));
    let Inbox::Automatic(cm) = cm else {
        unreachable!()
    };
    assert!(!cm.publications.is_empty());
}

#[tokio::test]
async fn active_refresh_ignores_rank_churn_but_not_membership_or_expiry() {
    let f = Fixture::new(3).await;
    let mut inbox = f
        .inbox(
            Keys::generate(),
            Keys::generate().public_key(),
            "rank-churn",
        )
        .await;
    inbox.persist = false;
    inbox.retained_urls = inbox.active_urls();
    inbox.advertised = inbox.retained_urls.clone();
    let mut ranked = inbox.retained_urls.clone();
    assert!(ranked.len() > 1);
    ranked.reverse();
    let stamp = inbox.cache.published_at;
    inbox.mailbox = Mailbox::empty(Keys::generate(), Keys::generate().public_key(), true);
    assert!(!inbox.keep_pool(&ranked, stamp));
    inbox.mailbox.locked_peer = Some(inbox.mailbox.peer);
    assert!(inbox.keep_pool(&ranked, stamp));
    assert!(!inbox.keep_pool(&ranked, stamp + 3600));
    ranked[0] = "wss://changed.example/".into();
    assert!(!inbox.keep_pool(&ranked, stamp));
}

#[tokio::test]
async fn unchanged_background_pool_preserves_sockets_ping_and_announcement() {
    let f = Fixture::new(3).await;
    let mut inbox = f
        .inbox(Keys::generate(), Keys::generate().public_key(), "unchanged")
        .await;
    inbox.next_catalogue = Instant::now() + Duration::from_secs(900);
    let before: Vec<_> = f
        .stores
        .iter()
        .map(|store| {
            let store = store.lock().unwrap();
            (store.connections, store.events.len())
        })
        .collect();
    let stamp = inbox.cache.published_at;
    inbox.schedule_refresh();
    inbox.ping_live().await.unwrap();
    assert!(inbox.mailbox.pings.iter().all(Option::is_some));
    let work = inbox
        .refreshes
        .join_next()
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(work.mailbox.sinks.is_empty());
    inbox.apply_refresh(work).await;
    assert_eq!(inbox.cache.published_at, stamp);
    assert!(inbox.mailbox.pings.iter().all(Option::is_some));
    for (store, before) in f.stores.iter().zip(before) {
        let store = store.lock().unwrap();
        assert_eq!((store.connections, store.events.len()), before);
    }
}

#[tokio::test]
async fn stale_signed_instance_recovers_once_without_extending_the_offer_deadline() {
    let f = Fixture::new(3).await;
    let host = Keys::generate();
    let client = Keys::generate();
    let mut hm = Inbox::Automatic(Box::new(
        f.inbox(host.clone(), client.public_key(), "challenge-host")
            .await,
    ));
    let mut cm = Inbox::Automatic(Box::new(
        f.inbox(client, host.public_key(), "challenge-client").await,
    ));
    let id = session_id().unwrap();
    cm.send(
        &Signal::new(
            id.clone(),
            Body::Connect {
                host_instance: session_id().unwrap(),
                route: 0,
                stream: crate::config::Video::default().into(),
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let ((), reply) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(
            async {
                let request = crate::session::await_request(&mut hm).await?;
                assert_eq!(request.session, id);
                assert!(request.targets_host(hm.instance()?));
                hm.send(&Signal::new(id.clone(), Body::Unavailable)?).await
            },
            cm.offer(&id, 0, crate::config::Video::default())
        )
    })
    .await
    .expect("stale signed metadata caused a full offer timeout")
    .unwrap();
    assert!(matches!(reply.body, Body::Unavailable));
}

#[tokio::test]
async fn background_discovery_preserves_live_non_anchor_during_catalogue_churn() {
    let f = Fixture::new(4).await;
    let mut inbox = f
        .inbox(Keys::generate(), Keys::generate().public_key(), "retained")
        .await;
    inbox.measure(vec![f.urls[3].clone()]).await;
    inbox.replace_with(BTreeMap::new()).await.unwrap();
    assert!(inbox.active_urls().contains(&f.urls[3]));
    for i in 0..MAX_CANDIDATES {
        f.monitor(2, &format!("wss://fresh-{i}.example/"));
    }
    inbox.next_catalogue = Instant::now();
    inbox.schedule_refresh();
    let work = inbox
        .refreshes
        .join_next()
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(work.cache.candidates.contains(&f.urls[3]));
    assert!(work.healthy.contains_key(&f.urls[3]));
    assert!(
        work.active_urls().is_empty(),
        "unchanged live pool must not be reopened"
    );
    assert!(inbox.active_urls().contains(&f.urls[3]));
    inbox.apply_refresh(work).await;
    assert!(inbox.retained_urls.is_empty());
    assert!(inbox.active_urls().contains(&f.urls[3]));
}

#[tokio::test]
async fn completed_refresh_preserves_replay_guard_revocation_and_reads_the_new_pool() {
    let f = Fixture::new(4).await;
    let host = Keys::generate();
    let client = Keys::generate();
    let mut hm = f.inbox(host.clone(), client.public_key(), "handoff").await;
    let instance = hm.mailbox.instance.clone();
    let old = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
    let wrapped = seal(&client, host.public_key(), &old).unwrap();
    publish(&f.network, &f.urls[0], &wrapped).await.unwrap();
    assert_eq!(hm.receive(None).await.unwrap().session, old.session);
    publish(&f.network, &f.urls[3], &wrapped).await.unwrap();
    for store in &f.stores[..2] {
        store.lock().unwrap().closed = true;
    }
    f.stores[1].lock().unwrap().ack_delay = Duration::from_secs(3);
    f.monitor(2, &f.urls[3]);
    hm.executor = Some(RefreshExecutor::start().await.unwrap());
    let worker = hm.executor.as_ref().unwrap().handle.clone();
    assert_ne!(worker.id(), hm.socket_owner.id());
    hm.schedule_refresh();
    let mut work = hm
        .refreshes
        .join_next()
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(work.urls.contains(&f.urls[3]));
    let delayed = seal(
        &host,
        client.public_key(),
        &Signal::new(session_id().unwrap(), Body::Reject).unwrap(),
    )
    .unwrap();
    let network = f.network.clone();
    let relay = f.urls[1].clone();
    work.publications.spawn(async move {
        let result = publish(&network, &relay, &delayed).await;
        (delayed.id, true, result.map(|()| None))
    });
    let empty = EventBuilder::new(Kind::RelayList, "")
        .custom_created_at(Timestamp::from(unix_seconds().unwrap() + 5))
        .finalize(&client)
        .unwrap();
    hm.cache.peer = Some(empty.clone());
    hm.refreshes.spawn(async move { Ok(Some(work)) });
    let fresh = Signal::new(old.session.clone(), Body::Unavailable).unwrap();
    publish(
        &f.network,
        &f.urls[3],
        &seal(&client, host.public_key(), &fresh).unwrap(),
    )
    .await
    .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(1), hm.receive(Some(&fresh.session)))
        .await
        .expect("new inbox was advertised but not drained")
        .unwrap();
    assert_eq!(received.session, fresh.session);
    assert!(
        matches!(received.body, Body::Unavailable),
        "a previously received message must not be replayed after handoff"
    );
    assert_eq!(hm.mailbox.instance, instance);
    assert_eq!(hm.cache.peer.as_ref().unwrap().id, empty.id);
    assert!(
        !hm.refreshes.is_empty(),
        "remaining fanout must remain owned without blocking receive"
    );
    assert_eq!(hm.socket_owner.id(), worker.id());
    // The replacement remains live until inbox teardown. A runtime handle
    // alone does not keep a Tokio reactor alive.
    let (ready, started) = tokio::sync::oneshot::channel();
    let sentinel = worker.spawn(async move {
        ready.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    assert!(!sentinel.is_finished());
    drop(hm);
    assert!(tokio::time::timeout(Duration::from_secs(3), sentinel)
        .await
        .unwrap()
        .unwrap_err()
        .is_cancelled());
}
#[tokio::test]
async fn stalled_catalogue_on_isolated_worker_keeps_dtls_video_flowing() {
    use crate::protocol::{Channel, Header};
    let f = Fixture::new(3).await;
    let mut inbox = f
        .inbox(Keys::generate(), Keys::generate().public_key(), "stream")
        .await;
    let (a, b, tx, rx) = crate::session::tests::pair().await;
    let worker = RefreshExecutor::start().await.unwrap();
    let worker_id = worker
        .handle
        .spawn(async { std::thread::current().id() })
        .await
        .unwrap();
    assert_ne!(worker_id, std::thread::current().id());
    inbox.executor = Some(worker);
    f.stores[2].lock().unwrap().stall_catalogue = true;
    inbox.next_catalogue = Instant::now();
    inbox.schedule_refresh();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !f.stores[2].lock().unwrap().catalogue_waiting {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("catalogue subscription never reached local relay");
    let mut bytes = [0; 128];
    let mut wire = Vec::new();
    for frame in 0..6 {
        Header {
            channel: Channel::Video,
            keyframe: frame == 0,
            sequence: frame,
            frame,
            part: 0,
            parts: 1,
            timestamp_us: u64::from(frame) * 16667,
            generation: 0,
            budget_10ms: 6,
        }
        .encode(b"encoded-fixture", &mut wire)
        .unwrap();
        tx.write(&wire, Some(Duration::from_secs(1))).await.unwrap();
        let n = rx
            .read(&mut bytes, Some(Duration::from_secs(1)))
            .await
            .unwrap();
        assert_eq!(&bytes[..n], wire.as_slice());
    }
    assert!(futures_util::poll!(Box::pin(inbox.refreshes.join_next())).is_pending());
    drop(inbox);
    let _ = tx.close().await;
    let _ = rx.close().await;
    a.close().await;
    b.close().await;
}
#[tokio::test]
async fn idle_catalogue_refresh_cannot_block_a_new_authenticated_request() {
    let f = Fixture::new(3).await;
    let host = Keys::generate();
    let client = Keys::generate();
    let mut hm = f
        .inbox(host.clone(), client.public_key(), "idle-host")
        .await;
    let mut cm = Inbox::Automatic(Box::new(
        f.inbox(client, host.public_key(), "idle-client").await,
    ));
    hm.next_tick = Instant::now();
    f.stores[2].lock().unwrap().stall_catalogue = true;
    let mut hm = Inbox::Automatic(Box::new(hm));
    let id = session_id().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::try_join!(crate::session::await_request(&mut hm), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cm.request(&id, 0, crate::config::Video::default()).await
        })
    })
    .await
    .expect("idle maintenance held up a newly arriving connection")
    .unwrap();
    assert_eq!(result.0.session, id);
}
#[tokio::test]
async fn whole_startup_deadline_includes_probe_and_advertisement() {
    let f = Fixture::new(3).await;
    {
        let mut store = f.stores[0].lock().unwrap();
        store.probe_delay = Duration::from_millis(6500);
        store.ack_delay = Duration::from_secs(1);
    }
    f.stores[2].lock().unwrap().stall_catalogue = true;
    let result = tokio::time::timeout(
        Duration::from_millis(9500),
        AutoMailbox::start(
            Keys::generate(),
            Keys::generate().public_key(),
            &f.cache("deadline"),
            f.network.clone(),
            vec![f.urls[0].clone()],
            vec![f.urls[2].clone()],
        ),
    )
    .await
    .expect("per-stage waits escaped the overall startup deadline");
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("probe plus advertisement exceeded the overall deadline"),
    };
    assert!(error.is::<tokio::time::error::Elapsed>());
}

#[tokio::test]
async fn cached_verified_relay_can_win_while_bootstrap_probes_are_slow() {
    let f = Fixture::new(4).await;
    for store in &f.stores[..2] {
        store.lock().unwrap().probe_delay = Duration::from_secs(3);
    }
    let path = f.cache("cached-first");
    Cache {
        version: 1,
        candidates: vec![f.urls[3].clone()],
        ..Default::default()
    }
    .write(&path)
    .await
    .unwrap();
    let mailbox = tokio::time::timeout(
        Duration::from_secs(1),
        AutoMailbox::start(
            Keys::generate(),
            Keys::generate().public_key(),
            &path,
            f.network.clone(),
            f.urls[..2].to_vec(),
            vec![f.urls[2].clone()],
        ),
    )
    .await
    .expect("cached working socket must not await bootstrap probe timeouts")
    .unwrap();
    assert_eq!(mailbox.active_urls(), vec![f.urls[3].clone()]);
}
#[tokio::test]
async fn fresh_catalogue_candidate_can_win_before_all_known_probes_timeout() {
    let f = Fixture::new(4).await;
    for store in &f.stores[..2] {
        store.lock().unwrap().probe_delay = Duration::from_secs(3);
    }
    f.monitor(2, &f.urls[3]);
    let mailbox = tokio::time::timeout(
        Duration::from_secs(1),
        AutoMailbox::start(
            Keys::generate(),
            Keys::generate().public_key(),
            &f.cache("catalogue-first"),
            f.network.clone(),
            f.urls[..2].to_vec(),
            vec![f.urls[2].clone()],
        ),
    )
    .await
    .expect("new catalogue candidates must not wait behind stalled bootstrap probes")
    .unwrap();
    assert_eq!(mailbox.active_urls(), vec![f.urls[3].clone()]);
}

#[tokio::test]
async fn restarted_host_ignores_stored_connect_but_accepts_new_instance_bound_request() {
    let f = Fixture::new(3).await;
    let client = Keys::generate();
    let host = Keys::generate();
    let old = f
        .inbox(host.clone(), client.public_key(), "epoch-host")
        .await;
    let old_instance = old.mailbox.instance.clone().unwrap();
    let mut client = Inbox::Automatic(Box::new(
        f.inbox(client, host.public_key(), "epoch-client").await,
    ));
    let old_id = session_id().unwrap();
    client
        .request(&old_id, 0, crate::config::Video::default())
        .await
        .unwrap();
    drop(old);
    let mut restarted = Inbox::Automatic(Box::new(
        f.inbox(
            host,
            match &client {
                Inbox::Automatic(mailbox) => mailbox.mailbox.keys.public_key(),
                _ => unreachable!(),
            },
            "epoch-host",
        )
        .await,
    ));
    let new_instance = restarted.instance().unwrap().to_string();
    assert_ne!(old_instance, new_instance);
    let fresh_id = session_id().unwrap();
    let (request, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(
            crate::session::await_request(&mut restarted),
            client.request(&fresh_id, 0, crate::config::Video::default())
        )
    })
    .await
    .expect("historical request blocked the current attempt")
    .unwrap();
    assert_eq!(request.session, fresh_id);
    assert!(request.targets_host(&new_instance));
    assert!(!request.targets_host(&old_instance));
}

#[tokio::test]
async fn manual_inbox_uses_authenticated_challenge_before_connecting() {
    let f = Fixture::new(3).await;
    let client_keys = Keys::generate();
    let host_keys = Keys::generate();
    let mut client = Mailbox::empty(client_keys.clone(), host_keys.public_key(), false);
    client.instance = Some(session_id().unwrap());
    let mut host = Mailbox::empty(host_keys, client_keys.public_key(), false);
    host.instance = Some(session_id().unwrap());
    assert!(
        client
            .attach(0, f.network.open(&f.urls[0]).await.unwrap())
            .await
    );
    assert!(
        host.attach(0, f.network.open(&f.urls[0]).await.unwrap())
            .await
    );
    let mut client = Inbox::Manual(Box::new(client));
    let mut host = Inbox::Manual(Box::new(host));
    let instance = host.instance().unwrap().to_string();
    let id = session_id().unwrap();
    let (accepted, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(
            crate::session::await_request(&mut host),
            client.request(&id, 0, crate::config::Video::default())
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(accepted.session, id);
    assert!(accepted.targets_host(&instance));
    host.send(&Signal::new(id.clone(), Body::Unavailable).unwrap())
        .await
        .unwrap();
    assert!(matches!(
        client
            .offer(&id, 0, crate::config::Video::default())
            .await
            .unwrap()
            .body,
        Body::Unavailable
    ));
}

#[tokio::test]
async fn early_reply_inboxes_survive_one_rate_limited_relay() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut host = f.inbox(b.clone(), a.public_key(), "reply-host").await;
    let mut client = AutoMailbox::start(
        a.clone(),
        b.public_key(),
        &f.cache("reply-client"),
        f.network.clone(),
        f.urls[..2].to_vec(),
        vec![],
    )
    .await
    .unwrap();
    // Model a second socket that finished during metadata lookup. A slow
    // probe must not block sending the signed reply paths on Connect.
    let network = f.network.clone();
    let url = f.urls[3].clone();
    let (rtt, socket) = probe_connected(&network, &url, 1).await.unwrap();
    let verified = client
        .startup_probes
        .spawn(async move { StartupResult::Probe(url, Ok((rtt, Box::new(socket)))) });
    client.startup_probes.spawn(std::future::pending());
    while !verified.is_finished() {
        tokio::task::yield_now().await;
    }
    let id = session_id().unwrap();
    let signal = client
        .with_reply_inbox(
            Signal::new(
                id.clone(),
                Body::Connect {
                    host_instance: host.mailbox.instance.clone().unwrap(),
                    route: 0,
                    stream: crate::config::Video::default().into(),
                },
            )
            .unwrap(),
        )
        .unwrap();
    let event = client.mailbox.seal_signal(&signal).unwrap();
    let received = host
        .mailbox
        .unseal_signal(&event, unix_seconds().unwrap())
        .unwrap();
    let urls = policy::inbox_list(
        received.reply_inbox.as_ref().unwrap(),
        a.public_key(),
        unix_seconds().unwrap(),
    )
    .unwrap();
    assert!(urls.len() >= 2 && urls.contains(&f.urls[3]));
    assert_eq!(urls, client.active_urls());
    host.observe_reply_inbox(&received);
    let known = host.cache.peer.as_ref().unwrap().id;
    let mut forged = received.clone();
    forged.reply_inbox = Some(Box::new(
        policy::announce(&Keys::generate(), &urls, unix_seconds().unwrap() + 10).unwrap(),
    ));
    host.observe_reply_inbox(&forged);
    assert_eq!(known, host.cache.peer.as_ref().unwrap().id);
    host.pause_writes(urls[0].clone());
    tokio::time::timeout(Duration::from_secs(2), async {
        host.send(&Signal::new(id.clone(), Body::Unavailable).unwrap())
            .await
            .unwrap();
        assert!(matches!(
            client.receive(Some(&id)).await.unwrap().body,
            Body::Unavailable
        ));
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn first_verified_anchor_does_not_wait_for_a_slow_anchor_or_catalogue() {
    let f = Fixture::new(4).await;
    f.stores[1].lock().unwrap().probe_delay = Duration::from_secs(3);
    f.stores[2].lock().unwrap().stall_catalogue = true;
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        AutoMailbox::start(
            Keys::generate(),
            Keys::generate().public_key(),
            &f.cache("first-ready"),
            f.network.clone(),
            f.urls[..2].to_vec(),
            vec![f.urls[2].clone()],
        ),
    )
    .await;
    let mailbox = result
        .expect("a verified anchor must advance startup without waiting for other probes")
        .unwrap();
    assert_eq!(mailbox.active_urls(), vec![f.urls[0].clone()]);
}

#[tokio::test]
async fn authenticated_trickle_drivers_exchange_end_of_candidates_and_preserve_dtls_video() {
    use crate::{
        candidate_exchange::{Remote, Snapshot},
        route::Attempt,
        session::candidates::{answer, Driver},
        transport::Endpoint,
    };
    let f = Fixture::new(3).await;
    f.stores[1].lock().unwrap().probe_delay = Duration::from_secs(3);
    f.stores[2].lock().unwrap().stall_catalogue = true;
    for store in &f.stores[..2] {
        store.lock().unwrap().list_delay = Duration::from_secs(3);
    }
    tokio::time::timeout(Duration::from_secs(3),async {
    let a = Keys::generate();
    let b = Keys::generate();
    let ap=f.cache("trickle-a");let bp=f.cache("trickle-b");
    let (am,bm)=tokio::try_join!(AutoMailbox::start(a.clone(),b.public_key(),&ap,f.network.clone(),f.urls[..2].to_vec(),vec![f.urls[2].clone()]),AutoMailbox::start(b,a.public_key(),&bp,f.network.clone(),f.urls[..2].to_vec(),vec![f.urls[2].clone()])).unwrap();
    let mut am=Inbox::Automatic(Box::new(am));let mut bm=Inbox::Automatic(Box::new(bm));
    let id = session_id().unwrap();
    let (request,())=tokio::try_join!(crate::session::await_request(&mut bm),am.request(&id,0,crate::config::Video::default())).unwrap();assert_eq!(request.session,id);
    let a = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
    let b = Endpoint::new(Attempt::Direct, None, true).await.unwrap();
    let mut ag = a.start_gathering().unwrap();
    let mut bg = b.start_gathering().unwrap();
    let ad = ag.initial(&a).await.unwrap();
    let bd = bg.initial(&b).await.unwrap();
    let offer=Signal::new(id.clone(),Body::Offer{description:bd.clone()}).unwrap();bm.send(&offer).await.unwrap();
    assert!(matches!(am.offer(&id,0,crate::config::Video::default()).await.unwrap().body,Body::Offer{..}));
    // Exercise candidate snapshots arriving before the Answer on real encrypted
    // NIP-59 messages, then the production driver and real ICE/DTLS below.
    let early = Snapshot {
        candidates: ad.candidates.clone(),
        complete: false,
    };
    // A liveness query sent while the offer was in flight is harmless.
    am.send(&Signal::new(id.clone(), Body::Discover).unwrap()).await.unwrap();
    am.send(
        &Signal::new(
            id.clone(),
            Body::Candidates {
                snapshot: early.clone(),
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    am.send(
        &Signal::new(
            id.clone(),
            Body::Answer {
                description: ad.clone(),
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let (answer, pending) = answer(&mut bm, &offer).await.unwrap();
    assert_eq!(pending, Some(early));
    a.prepare_remote(&bd).unwrap();
    b.prepare_remote(&answer).unwrap();
    let mut am = SessionInbox::new(am);
    let mut bm = SessionInbox::new(bm);
    let left = Driver {
        endpoint: &a,
        mailbox: &mut am,
        gathering: ag,
        local: Snapshot {
            candidates: ad.candidates.clone(),
            complete: false,
        },
        remote: Remote::new(bd.candidates.clone()).unwrap(),
        session: &id,
    }
    .run();
    let right = Driver {
        endpoint: &b,
        mailbox: &mut bm,
        gathering: bg,
        local: Snapshot {
            candidates: bd.candidates.clone(),
            complete: false,
        },
        remote: Remote::new(ad.candidates.clone()).unwrap(),
        session: &id,
    }
    .run();
    tokio::pin!(left, right);
    let (ac,bc)=tokio::time::timeout(Duration::from_secs(3),async{tokio::select!{
        value=async{tokio::try_join!(a.establish_prepared(&bd,true),b.establish_prepared(&ad,false))}=>value.unwrap(),
        _=&mut left=>panic!("driver terminated"),_=&mut right=>panic!("driver terminated")
    }}).await.expect("local authenticated session exceeded three seconds");
    ac.write(b"encoded-fixture", Some(Duration::from_secs(1)))
        .await
        .unwrap();
    let mut bytes = [0; 64];
    let n = bc
        .read(&mut bytes, Some(Duration::from_secs(1)))
        .await
        .unwrap();
    assert_eq!(&bytes[..n], b"encoded-fixture");
    // Drive both final snapshots to the ordinary maintenance state, without
    // allowing signaling maintenance to hold up the media connection.
    tokio::select! {_=&mut left=>panic!("driver stopped"),_=&mut right=>panic!("driver stopped"),_=tokio::time::sleep(Duration::from_millis(100))=>{}}
    let _ = ac.close().await;
    let _ = bc.close().await;
    a.close().await;
    b.close().await;
    }).await.expect("cold relay discovery through first authenticated encoded bytes exceeded three seconds");
}

#[tokio::test]
async fn reused_socket_keeps_an_authenticated_reply_arriving_before_its_publication_ack() {
    let f = Fixture::new(3).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a.clone(), b.public_key(), "reuse-a").await;
    let _bm = f.inbox(b.clone(), a.public_key(), "reuse-b").await;
    am.healthy.get_mut(&f.urls[0]).unwrap().0 = 1;
    am.healthy.get_mut(&f.urls[1]).unwrap().0 = u64::MAX / 2;
    let request = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
    let reply = Signal::new(request.session.clone(), Body::Unavailable).unwrap();
    f.stores[0]
        .lock()
        .unwrap()
        .early_replies
        .push(seal(&b, a.public_key(), &reply).unwrap());
    let before: usize = f.stores.iter().map(|s| s.lock().unwrap().connections).sum();
    am.send(&request).await.unwrap();
    assert_eq!(am.pending.len(), 1);
    let received = am.receive(Some(&request.session)).await.unwrap();
    assert!(matches!(received.body, Body::Unavailable));
    let after: usize = f.stores.iter().map(|s| s.lock().unwrap().connections).sum();
    assert!(
        after - before <= 1,
        "metadata lookup or primary publication unnecessarily reopened WebSockets"
    );
    for i in 0..10 {
        am.buffer_signal(Box::new(
            Signal::new(format!("{i:032x}"), Body::Reject).unwrap(),
        ));
    }
    assert_eq!(am.pending.len(), 8);
    am.pending[0].expires = 0;
    assert!(am.take_pending(Some(&"0".repeat(32))).unwrap().is_none());
    assert_eq!(am.pending.len(), 7);
}

#[tokio::test]
async fn cached_standbys_do_not_delay_a_reachable_bootstrap_and_are_expanded_later() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let path = f.cache("warm");
    Cache {
        version: 1,
        candidates: vec![f.urls[3].clone()],
        ..Cache::default()
    }
    .write(&path)
    .await
    .unwrap();
    f.stores[3].lock().unwrap().ack_delay = Duration::from_secs(2);
    let mut am = tokio::time::timeout(
        Duration::from_secs(1),
        AutoMailbox::start(
            a,
            b.public_key(),
            &path,
            f.network.clone(),
            f.urls[..2].to_vec(),
            vec![f.urls[2].clone()],
        ),
    )
    .await
    .expect("cached standby probe held up reachable shared inboxes")
    .unwrap();
    let ready = am.active_urls();
    assert!(!ready.is_empty() && ready.iter().all(|u| f.urls[..2].contains(u)));
    assert!(!ready.contains(&f.urls[3]));
    assert!(
        am.healthy.values().all(|(_, stamp)| stamp.is_none()),
        "startup samples require background measurement without backdating Instant"
    );
    assert!(am.cache.candidates.contains(&f.urls[3]));
    am.tick().await.unwrap();
    assert!(am.healthy.values().all(|(_, stamp)| stamp.is_some()));
    assert!(am.active_urls().contains(&f.urls[3]));
}
struct Fixture {
    network: Network,
    urls: Vec<String>,
    stores: Vec<Arc<Mutex<Store>>>,
    buses: Vec<broadcast::Sender<Event>>,
    task: JoinHandle<()>,
    directory: PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
fn matches_filter(event: &Event, filter: &Value) -> bool {
    if let Some(kinds) = filter["kinds"].as_array() {
        if !kinds.contains(&json!(event.kind.as_u16())) {
            return false;
        }
    }
    if let Some(authors) = filter["authors"].as_array() {
        if !authors.contains(&json!(event.pubkey.to_hex())) {
            return false;
        }
    }
    if let Some(recipients) = filter["#p"].as_array() {
        if !event.tags.iter().any(|tag| {
            let s = tag.as_slice();
            s.len() >= 2 && s[0] == "p" && recipients.contains(&json!(s[1]))
        }) {
            return false;
        }
    }
    true
}
impl Fixture {
    async fn new(count: usize) -> Self {
        let certificate = rcgen::generate_simple_self_signed(vec!["relay.example".into()]).unwrap();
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
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let stores: Vec<_> = (0..count)
            .map(|_| Arc::new(Mutex::new(Store::default())))
            .collect();
        let buses: Vec<_> = (0..count)
            .map(|_| broadcast::channel::<Event>(256).0)
            .collect();
        let state = stores.clone();
        let broadcasts = buses.clone();
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let state = state.clone();
                let buses = buses.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let chosen = Arc::new(Mutex::new(0usize));
                    let select = chosen.clone();
                    let callback=move |req:&tokio_tungstenite::tungstenite::handshake::server::Request,response:tokio_tungstenite::tungstenite::handshake::server::Response|{
                        *select.lock().unwrap()=req.uri().path().trim_matches('/').parse().unwrap();Ok(response)
                    };
                    let Ok(mut socket) = tokio_tungstenite::accept_hdr_async(tls, callback).await
                    else {
                        return;
                    };
                    let index = *chosen.lock().unwrap();
                    let store = state[index].clone();
                    let bus = &buses[index];
                    let mut rx = bus.subscribe();
                    let mut subscriptions: BTreeMap<String, Value> = BTreeMap::new();
                    store.lock().unwrap().connections += 1;
                    if store.lock().unwrap().offline {
                        return;
                    }
                    // NIP-42 optional challenge: anonymous operations still work.
                    let _ = socket
                        .send(Message::Text(
                            json!(["AUTH", "synthetic-challenge"]).to_string().into(),
                        ))
                        .await;
                    loop {
                        tokio::select! {
                            incoming=socket.next()=>{
                                let Some(Ok(message))=incoming else{return};
                            if store.lock().unwrap().offline{let _=socket.close(None).await;return}
                                let Message::Text(text)=message else {if let Message::Ping(bytes)=message {let _=socket.send(Message::Pong(bytes)).await;}continue};
                                let value:Value=serde_json::from_str(&text).unwrap();
                                if value[0]=="EVENT" {
                                    let event:Event=serde_json::from_value(value[1].clone()).unwrap();assert!(event.verify().is_ok());
                                    let (accepted,reason)={let state=store.lock().unwrap();(!state.reject && !state.limited,if state.limited {"rate-limited: fixture"}else{""})};
                                    if accepted {store.lock().unwrap().events.push(event.clone());}
                                    let replies=std::mem::take(&mut store.lock().unwrap().early_replies);
                                    for reply in replies {if socket.send(Message::Text(json!(["EVENT","evoparseq",reply]).to_string().into())).await.is_err(){return}}
                                    let delay={let state=store.lock().unwrap();state.ack_delay+if subscriptions.contains_key("evoparseq-probe"){state.probe_delay}else{Duration::ZERO}};
                                    tokio::time::sleep(delay).await;
                                    if socket.send(Message::Text(json!(["OK",event.id.to_hex(),accepted,reason]).to_string().into())).await.is_err(){return}
                                    if accepted {let _=bus.send(event);}
                                    if store.lock().unwrap().close_after_ack {let _=socket.close(None).await;return}
                                } else if value[0]=="REQ" {
                                    if value[1]==PEER_LIST_SUBSCRIPTION && store.lock().unwrap().deny_peer_lists {
                                        let _=socket.send(Message::Text(json!(["CLOSED",PEER_LIST_SUBSCRIPTION,"unsupported: fixture"]).to_string().into())).await;continue;
                                    }
                                    if value[1].as_str().is_some_and(|id| id.starts_with("evoparseq-list-")) {
                                        let delay = {let mut state=store.lock().unwrap();state.list_queries+=1;state.list_delay};
                                        tokio::time::sleep(delay).await;
                                    }
                                    if value[2]["kinds"][0]==30166 && store.lock().unwrap().stall_catalogue {store.lock().unwrap().catalogue_waiting=true;std::future::pending::<()>().await;}
                                    let id=value[1].as_str().unwrap().to_string();let filter=value[2].clone();
                                    if store.lock().unwrap().closed {let _=socket.send(Message::Text(json!(["CLOSED",id,"auth-required: fixture"]).to_string().into())).await;continue}
                                    let events=store.lock().unwrap().events.clone();
                                    if filter["limit"]!=0 {for event in events {if matches_filter(&event,&filter) && socket.send(Message::Text(json!(["EVENT",id,event]).to_string().into())).await.is_err(){return}}}
                                    if socket.send(Message::Text(json!(["EOSE",id]).to_string().into())).await.is_err(){return}
                                    subscriptions.insert(id,filter);
                                } else if value[0]=="CLOSE" {if let Some(id)=value[1].as_str(){subscriptions.remove(id);}}
                            },
                            outgoing=rx.recv()=>{
                                let Ok(event)=outgoing else{return};
                                for (id,filter) in &subscriptions {if matches_filter(&event,filter) && socket.send(Message::Text(json!(["EVENT",id,event]).to_string().into())).await.is_err(){return}}
                            }
                        }
                    }
                });
            }
        });
        let urls: Vec<_> = (0..count)
            .map(|i| format!("wss://relay.example/{i}"))
            .collect();
        let network = Network {
            fixture: Some(FixtureNetwork {
                addresses: urls.iter().map(|u| (u.clone(), address)).collect(),
                connector: tokio_tungstenite::Connector::Rustls(Arc::new(client)),
            }),
        };
        let directory =
            std::env::temp_dir().join(format!("evoparseq-relays-{}", session_id().unwrap()));
        tokio::fs::create_dir(&directory).await.unwrap();
        Self {
            network,
            urls,
            stores,
            buses: broadcasts,
            task,
            directory,
        }
    }
    fn cache(&self, name: &str) -> PathBuf {
        self.directory.join(name)
    }
    async fn inbox(&self, keys: Keys, peer: PublicKey, name: &str) -> AutoMailbox {
        let mut inbox = AutoMailbox::start(
            keys,
            peer,
            &self.cache(name),
            self.network.clone(),
            self.urls[..2].to_vec(),
            vec![self.urls[2].clone()],
        )
        .await
        .unwrap();
        // Establish deterministic stored metadata before a test injects faults
        // into later publications. Production start still advances on one ACK.
        inbox.measure(self.urls[..2].to_vec()).await;
        inbox.replace().await.unwrap();
        while inbox.publications.join_next().await.is_some() {}
        inbox
    }
    fn monitor(&self, index: usize, url: &str) {
        let event = EventBuilder::new(Kind::Custom(30166), "")
            .tags([Tag::custom("d", [url])])
            .finalize(&Keys::generate())
            .unwrap();
        self.stores[index].lock().unwrap().events.push(event);
    }
}

#[tokio::test]
async fn inbox_advertisement_finishes_on_one_bootstrap_ack_and_background_tasks_run_without_maintenance(
) {
    let f = Fixture::new(3).await;
    let mut am = f
        .inbox(Keys::generate(), Keys::generate().public_key(), "advertise")
        .await;
    f.stores[1].lock().unwrap().ack_delay = Duration::from_secs(2);
    let urls = am.active_urls();
    am.healthy.get_mut(&f.urls[0]).unwrap().0 = 1;
    am.healthy.get_mut(&f.urls[1]).unwrap().0 = u64::MAX / 2;
    tokio::time::timeout(Duration::from_secs(1), am.advertise(&urls))
        .await
        .expect("slow second bootstrap delayed an acknowledged inbox")
        .unwrap();
    assert_eq!(am.advertised, urls);
    assert!(am.publications.len() <= MAX_PUBLICATIONS);
    // Simulate ICE/DTLS work: the mailbox itself is not polled here.
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let (_, eligible, result) = am
        .publications
        .try_join_next()
        .expect("background publication did not finish independently")
        .unwrap();
    assert!(eligible);
    assert!(result.is_ok());
}

#[tokio::test]
async fn first_ack_advances_signaling_while_other_publications_finish_and_acks_stay_correlated() {
    let f = Fixture::new(3).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a.clone(), b.public_key(), "fast-a").await;
    let _bm = f.inbox(b, a.public_key(), "fast-b").await;
    f.stores[1].lock().unwrap().ack_delay = Duration::from_secs(2);
    let before = f.stores[1].lock().unwrap().events.len();
    am.healthy.get_mut(&f.urls[0]).unwrap().0 = 1;
    am.healthy.get_mut(&f.urls[1]).unwrap().0 = u64::MAX / 2;
    let first = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
    tokio::time::timeout(Duration::from_secs(1), am.send(&first))
        .await
        .expect("slow unrelated relay held up the accepted signal")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while f.stores[1].lock().unwrap().events.len() == before {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("background publication did not reach the other recipient");
    // Both destinations receive attempts; an old event's later successful ACK
    // must not make a new event succeed when every recipient rejects it.
    for store in &f.stores[..2] {
        store.lock().unwrap().reject = true;
    }
    let second = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), am.send(&second))
            .await
            .unwrap()
            .is_err()
    );
}

#[tokio::test]
async fn session_reply_is_received_before_due_slow_catalogue_maintenance() {
    let f = Fixture::new(3).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a.clone(), b.public_key(), "reply-a").await;
    let mut bm = f.inbox(b, a.public_key(), "reply-b").await;
    f.stores[2].lock().unwrap().stall_catalogue = true;
    am.next_tick = Instant::now() - Duration::from_secs(1);
    am.next_catalogue = Instant::now() - Duration::from_secs(1);
    let response = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(am.receive(Some(&response.session)), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            bm.send(&response).await
        })
    })
    .await
    .expect("due catalogue maintenance delayed the paired reply beyond the ICE startup budget");
    assert_eq!(result.0.unwrap().session, response.session);
    result.1.unwrap();
}

#[tokio::test]
async fn anonymous_probes_require_ack_and_readback_but_ignore_optional_auth() {
    let f = Fixture::new(3).await;
    assert!(probe(&f.network, &f.urls[0]).await.is_ok());
    f.stores[0].lock().unwrap().reject = true;
    assert!(probe(&f.network, &f.urls[0]).await.is_err());
    f.stores[0].lock().unwrap().reject = false;
    f.stores[0].lock().unwrap().closed = true;
    assert!(probe(&f.network, &f.urls[0]).await.is_err());
    assert!(
        peer_list(&f.network, &f.urls[0], Keys::generate().public_key())
            .await
            .is_err()
    );
    assert!(catalogue(&f.network, &f.urls[0]).await.is_err());
    let event = policy::announce(
        &Keys::generate(),
        &[f.urls[0].clone()],
        unix_seconds().unwrap(),
    )
    .unwrap();
    f.stores[1].lock().unwrap().reject = true;
    assert!(publish(&f.network, &f.urls[1], &event).await.is_err());
    assert!(f.network.open("wss://127.0.0.1/").await.is_err());
    assert!(f.network.open("wss://unknown.example/").await.is_err());
    assert!(Network::default().open("wss://127.0.0.1/").await.is_err());
    assert_eq!(
        Network::addresses(&url::Url::parse("wss://8.8.8.8/").unwrap())
            .await
            .unwrap()[0]
            .to_string(),
        "8.8.8.8:443"
    );
    assert_eq!(
        Network::addresses(&url::Url::parse("wss://[2606:4700:4700::1111]:8443/").unwrap())
            .await
            .unwrap()[0]
            .to_string(),
        "[2606:4700:4700::1111]:8443"
    );
    assert!(
        Network::addresses(&url::Url::parse("wss://127.0.0.1/").unwrap())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn different_local_pools_exchange_paired_encrypted_signals_and_refill() {
    let f = Fixture::new(14).await;
    for url in &f.urls[3..] {
        f.monitor(2, url);
    }
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a.clone(), b.public_key(), "a").await;
    let mut bm = f.inbox(b.clone(), a.public_key(), "b").await;
    am.discover().await;
    assert_eq!(am.cache.candidates.len(), 11);
    am.measure(am.cache.candidates.clone()).await;
    am.replace().await.unwrap();
    assert_eq!(am.active_urls().len(), TARGET);
    // B has only its two shared anchors; A has ten. No relay-to-relay gossip.
    assert_eq!(bm.active_urls().len(), 2);
    let signal = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
    am.send(&signal).await.unwrap();
    assert_eq!(
        bm.receive(Some(&signal.session)).await.unwrap().session,
        signal.session
    );
    let response = Signal::new(signal.session.clone(), Body::Unavailable).unwrap();
    bm.send(&response).await.unwrap();
    assert_eq!(
        am.receive(Some(&signal.session)).await.unwrap().session,
        signal.session
    );
    let replay = am.mailbox.seen.len();
    let removed = am.active_urls()[0].clone();
    am.healthy.remove(&removed);
    am.replace().await.unwrap();
    assert_eq!(am.active_urls().len(), TARGET);
    assert!(!am.active_urls().contains(&removed));
    assert_eq!(am.mailbox.seen.len(), replay);
    // Ordinary health work neither stops media nor repeats publication when
    // membership is stable. Retain the replay guard across pool replacement.
    am.next_catalogue = Instant::now() + Duration::from_secs(900);
    am.tick().await.unwrap();
    let final_signal = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
    bm.send(&final_signal).await.unwrap();
    assert_eq!(
        am.receive(Some(&final_signal.session))
            .await
            .unwrap()
            .session,
        final_signal.session
    );
    assert!(am.mailbox.pings.iter().all(Option::is_none));
}

#[tokio::test]
async fn signed_empty_revocation_beats_cached_list_and_failed_migration_keeps_inbox() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a.clone(), b.public_key(), "a").await;
    assert!(am.recipient().await.is_err());
    let old = policy::announce(&b, &[f.urls[3].clone()], unix_seconds().unwrap()).unwrap();
    publish(&f.network, &f.urls[0], &old).await.unwrap();
    assert_eq!(am.recipient().await.unwrap(), [f.urls[3].clone()]);
    let empty = EventBuilder::new(Kind::RelayList, "")
        .custom_created_at(Timestamp::from(old.created_at.as_secs() + 1))
        .finalize(&b)
        .unwrap();
    publish(&f.network, &f.urls[1], &empty).await.unwrap();
    assert!(am.recipient().await.is_err());
    assert_eq!(am.cache.peer.as_ref().unwrap().id, empty.id);
    let active = am.active_urls();
    am.measure(vec![f.urls[3].clone()]).await;
    for store in &f.stores[..2] {
        store.lock().unwrap().reject = true;
    }
    assert!(am.replace().await.is_err());
    assert_eq!(am.active_urls(), active);
    // Total metadata outage remains an error to signaling, while maintain()
    // stays pending instead of terminating an already established media path.
    let mut inbox = Inbox::Automatic(Box::new(am));
    tokio::select! { result=inbox.maintain()=>panic!("maintenance ended: {result:?}"),_=tokio::time::sleep(Duration::from_millis(50))=>{} }
    let _ = Inbox::Manual(Box::new(Mailbox::empty(a, b.public_key(), false)));
}

#[tokio::test]
async fn cache_roundtrip_limits_signature_validation_and_replaceable_order() {
    let f = Fixture::new(3).await;
    let peer = Keys::generate();
    let path = f.cache("public.json");
    let event = policy::announce(&peer, &[f.urls[0].clone()], unix_seconds().unwrap()).unwrap();
    let cache = Cache {
        version: 1,
        candidates: vec![f.urls[0].clone(), "wss://10.0.0.1/".into()],
        peer: Some(event.clone()),
        published_at: 1,
    };
    cache.write(&path).await.unwrap();
    let read = Cache::read(&path, peer.public_key()).await;
    assert_eq!(read.candidates, [f.urls[0].clone()]);
    assert_eq!(read.peer.unwrap().id, event.id);
    assert!(Cache::read(&path, Keys::generate().public_key())
        .await
        .peer
        .is_none());
    cache.write(&path).await.unwrap(); // replacement is supported on Windows.
    tokio::fs::write(&path, vec![0; CACHE_LIMIT + 1])
        .await
        .unwrap();
    assert!(Cache::read(&path, peer.public_key()).await.peer.is_none());
    tokio::fs::write(&path, b"{}").await.unwrap();
    assert_eq!(Cache::read(&path, peer.public_key()).await.version, 0);
    let mut invalid = cache;
    invalid.version = 2;
    invalid.write(&path).await.unwrap();
    assert_eq!(Cache::read(&path, peer.public_key()).await.version, 0);
    assert!(invalid.write(&f.cache("absent/fail")).await.is_err());
    assert!(newer_event(&event, None));
    assert!(!newer_event(&event, Some(&event)));
    let newer =
        policy::announce(&peer, &[f.urls[1].clone()], event.created_at.as_secs() + 1).unwrap();
    assert!(newer_event(&newer, Some(&event)));
    assert!(!newer_event(&event, Some(&newer)));
    let tie = policy::announce(&peer, &[f.urls[1].clone()], event.created_at.as_secs()).unwrap();
    assert_eq!(newer_event(&tie, Some(&event)), tie.id < event.id);
}

#[tokio::test]
async fn health_failure_recovers_after_cooldown_without_infinite_extension() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a.clone(), b.public_key(), "health").await;
    am.next_catalogue = Instant::now() + Duration::from_secs(900);
    am.mailbox.live.fill(false);
    am.healthy.clear();
    for store in &f.stores[..2] {
        store.lock().unwrap().offline = true;
    }
    assert!(am.tick().await.is_err());
    let first = am.cooldown[&f.urls[0]];
    assert!(am.tick().await.is_err());
    assert_eq!(am.cooldown[&f.urls[0]], first);
    for store in &f.stores[..2] {
        store.lock().unwrap().offline = false;
    }
    for until in am.cooldown.values_mut() {
        *until = Instant::now() - Duration::from_secs(1);
    }
    am.tick().await.unwrap();
    assert_eq!(am.active_urls().len(), 2);
    // Missing Pong on one connection is failed health, not positive evidence
    // about the unrelated live route. Replacement retains the paired inbox.
    am.mailbox.pings[0] = Some((vec![1], Instant::now() - HEALTH_INTERVAL));
    am.measure(vec![f.urls[3].clone()]).await;
    am.tick().await.unwrap();
    assert_eq!(am.active_urls().len(), 2);
    let signal = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
    let recipient = policy::announce(&b, &[f.urls[3].clone()], unix_seconds().unwrap()).unwrap();
    publish(&f.network, &f.urls[1], &recipient).await.unwrap();
    f.stores[3].lock().unwrap().reject = true;
    assert!(am.send(&signal).await.is_err());
    let mut inbox = Inbox::Automatic(Box::new(am));
    tokio::select! { result=inbox.receive(None)=>panic!("unexpected inbound signal: {}",result.is_ok()),_=tokio::time::sleep(Duration::from_millis(50))=>{} }
    // Manual maintenance is permanently idle and introduces no relay timers.
    let mut manual = Inbox::Manual(Box::new(Mailbox::empty(a, b.public_key(), false)));
    tokio::select! { result=manual.maintain()=>panic!("manual maintenance ended: {result:?}"),_=tokio::time::sleep(Duration::from_millis(10))=>{} }
    assert!(manual.receive(None).await.is_err());
    assert!(manual.send(&signal).await.is_err());
}

#[tokio::test]
async fn fresh_catalogue_replaces_old_standbys_and_bounds_health_history() {
    let f = Fixture::new(4).await;
    let a = Keys::generate();
    let b = Keys::generate();
    let mut am = f.inbox(a, b.public_key(), "churn").await;
    let now = Instant::now();
    for i in 0..MAX_CANDIDATES {
        let url = format!("wss://old-{i}.example/");
        am.cache.candidates.push(url.clone());
        am.healthy.insert(url.clone(), (1, Some(now)));
        am.cooldown.insert(url, now + HEALTH_INTERVAL);
        f.monitor(2, &format!("wss://fresh-{i}.example/"));
    }
    let active = am.active_urls();
    am.discover().await;
    assert_eq!(am.cache.candidates.len(), MAX_CANDIDATES - am.anchors.len());
    assert!(am.cache.candidates.iter().all(|url| url.contains("fresh-")));
    assert!(am.cooldown.is_empty());
    assert!(am.healthy.keys().all(|url| active.contains(url)));
    assert_eq!(am.active_urls(), active);
    // Monitoring outages preserve the bounded cache and live inbox.
    f.stores[2].lock().unwrap().offline = true;
    let previous = am.cache.candidates.clone();
    am.discover().await;
    assert_eq!(am.cache.candidates, previous);
    assert_eq!(am.active_urls(), active);
}

#[cfg(windows)]
#[tokio::test]
async fn relay_credentials_precede_connect_and_direct_never_requests_them() {
    use crate::{
        route::Attempt,
        transport::{Turn, TurnProvider},
    };
    struct FailingProvider {
        calls: Vec<Attempt>,
    }
    impl TurnProvider for FailingProvider {
        fn available(&self) -> bool {
            true
        }
        async fn credentials(&mut self, attempt: Attempt) -> Result<Turn> {
            self.calls.push(attempt);
            bail!("synthetic credential failure before Connect")
        }
    }
    let mut inbox = Inbox::Manual(Box::new(Mailbox::empty(
        Keys::generate(),
        Keys::generate().public_key(),
        false,
    )));
    let mut provider = FailingProvider { calls: Vec::new() };
    for attempt in [Attempt::TurnUdp, Attempt::TurnTcp, Attempt::TurnTls] {
        let error = crate::session::request_offer(
            &mut inbox,
            &session_id().unwrap(),
            attempt,
            crate::config::Video::default(),
            &mut provider,
        )
        .await
        .err()
        .unwrap();
        // An empty inbox cannot send Discover/Connect. The provider's error
        // must win before signaling starts the remote host's answer window.
        assert!(format!("{error:#}").contains("synthetic credential failure before Connect"));
    }
    assert_eq!(
        provider.calls,
        [Attempt::TurnUdp, Attempt::TurnTcp, Attempt::TurnTls]
    );
    let error = crate::session::request_offer(
        &mut inbox,
        &session_id().unwrap(),
        Attempt::Direct,
        crate::config::Video::default(),
        &mut provider,
    )
    .await
    .err()
    .unwrap();
    assert!(!format!("{error:#}").contains("synthetic credential failure"));
    assert_eq!(provider.calls.len(), 3);
}
#[cfg(windows)]
async fn protected_pair() -> (Fixture, Inbox, Mailbox) {
    let f = Fixture::new(3).await;
    let a = crate::secure::Identity::generate();
    let b = crate::secure::Identity::generate();
    let ap = crate::secure::Peer::parse(&a.public.to_string()).unwrap();
    let bp = crate::secure::Peer::parse(&b.public.to_string()).unwrap();
    let mut client = Mailbox::empty(a.keys.clone(), b.keys.public_key(), false);
    let mut host = Mailbox::empty(b.keys.clone(), a.keys.public_key(), false);
    client.protection = Some(Arc::new(super::super::Protection {
        identity: a.into(),
        peer: bp,
    }));
    host.protection = Some(Arc::new(super::super::Protection {
        identity: b.into(),
        peer: ap,
    }));
    for m in [&mut client, &mut host] {
        m.instance = Some(session_id().unwrap());
        assert!(m.attach(0, f.network.open(&f.urls[0]).await.unwrap()).await);
    }
    let client = Inbox::Manual(Box::new(client));

    (f, client, host)
}

#[cfg(windows)]
#[tokio::test]
async fn unavailable_direct_reaches_pinned_tailcat_media() -> Result<()> {
    use crate::{
        media::{Source, Worker},
        route::Attempt,
        session,
        transport::{Turn, TurnProvider},
    };
    struct Offline;
    impl TurnProvider for Offline {
        fn available(&self) -> bool {
            false
        }
        async fn credentials(&mut self, _: Attempt) -> Result<Turn> {
            panic!("no TURN configured")
        }
    }
    struct Still(bool);
    impl Source for Still {
        fn poll(&mut self) -> Result<Option<Vec<u8>>> {
            if std::mem::take(&mut self.0) {
                return Ok(Some(vec![0, 0, 1, 0x65, 7]));
            }
            std::thread::sleep(Duration::from_millis(2));
            Ok(None)
        }
        fn request_keyframe(&self) -> Result<()> {
            Ok(())
        }
        fn set_bitrate(&mut self, _: u32) -> Result<()> {
            Ok(())
        }
    }
    struct Sink(
        Option<tokio::sync::oneshot::Sender<()>>,
        Arc<crate::control::Panel>,
    );
    impl session::VideoSink for Sink {
        fn panel(&self) -> Option<Arc<crate::control::Panel>> {
            Some(self.1.clone())
        }
        async fn frame(&mut self, bytes: &[u8]) -> Result<bool> {
            assert_eq!(bytes, [0, 0, 1, 0x65, 7]);
            if let Some(done) = self.0.take() {
                let _ = done.send(());
            }
            Ok(true)
        }
    }
    let (_fixture, client, host) = protected_pair().await;
    crate::tailcat::tests::install_session_fixture();
    let mut host = Inbox::Manual(Box::new(host));
    let settings: crate::config::Settings = serde_json::from_str(
        r#"{"identity":"unused","peer":"unused","route":"automatic-tailcat"}"#,
    )?;
    let (done, received) = tokio::sync::oneshot::channel();
    let (stop, wait) = tokio::sync::oneshot::channel();
    let server = async {
        let direct = session::await_request(&mut host).await?;
        assert!(matches!(direct.body, Body::Connect { route: 0, .. }));
        host.send(&Signal::new(direct.session, Body::Unavailable)?)
            .await?;
        session::serve_sessions(
            settings.video,
            host,
            true,
            |stream| {
                assert_eq!(stream.video.bitrate, crate::tailcat::VIDEO_CAP);
                Worker::spawn(|| Ok(Still(true)))
            },
            async {
                wait.await?;
                Ok(())
            },
            || async { panic!("unexpected reconnect") },
        )
        .await
    };
    let peer = async {
        let mut sink = Sink(Some(done), Arc::default());
        session::receive_with_inbox(
            &settings,
            &mut sink,
            async {
                received.await?;
                Ok(())
            },
            &mut Offline,
            async { Ok(client) },
        )
        .await?;
        assert_eq!(*sink.1.route.lock().unwrap(), "Tailcat (5 Mbps)");
        let _ = stop.send(());
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(12), async {
        tokio::try_join!(server, peer)
    })
    .await??;
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn host_restarts_after_rejections_and_releases_each_idle_capture() {
    use crate::{
        config::Video,
        media::{Source, Worker},
        route::Attempt,
        transport::Endpoint,
    };
    struct Still(bool, tokio::sync::mpsc::UnboundedSender<()>);
    impl Drop for Still {
        fn drop(&mut self) {
            self.1.send(()).unwrap();
        }
    }
    impl Source for Still {
        fn poll(&mut self) -> Result<Option<Vec<u8>>> {
            if std::mem::take(&mut self.0) {
                return Ok(Some(vec![0, 0, 1, 0x65, 7]));
            }
            std::thread::sleep(Duration::from_millis(2));
            Ok(None)
        }
        fn request_keyframe(&self) -> Result<()> {
            Ok(())
        }
        fn set_bitrate(&mut self, _: u32) -> Result<()> {
            Ok(())
        }
    }
    let (_fixture, mut client, host) = protected_pair().await;
    let (release, mut released) = tokio::sync::mpsc::unbounded_channel();
    let (stop, wait) = tokio::sync::oneshot::channel();
    let video = Video {
        fps: 30,
        ..Video::default()
    };
    let server = crate::session::serve_sessions(
        video,
        Inbox::Manual(Box::new(host)),
        true,
        |_| {
            let tx = release.clone();
            Worker::spawn(move || Ok(Still(true, tx)))
        },
        async {
            wait.await?;
            Ok(())
        },
        || async { panic!("healthy mailbox must be reused") },
    );
    let peer = async {
        // Reuse the same protected inbox across both back-to-back starts
        // and a rejected configuration between successful sessions.
        for fps in [60, 30, 30, 60, 30] {
            let id = session_id()?;
            let requested = Video { fps, ..video };
            client.request(&id, 0, requested).await?;
            let offer = client.offer(&id, 0, requested).await?;
            if fps == 60 {
                assert!(matches!(offer.body, Body::Reject));
                continue;
            }
            let Body::Offer { description } = offer.body else {
                panic!("missing offer")
            };
            let mut endpoint = Endpoint::new(Attempt::Direct, None, true).await?;
            endpoint.secure(client.protection())?;
            client
                .send(&Signal::new(
                    id,
                    Body::Answer {
                        description: endpoint.description().await?,
                    },
                )?)
                .await?;
            let conn = endpoint.establish(&description, true).await?;
            let mut packet = [0; 1100];
            let n = conn.read(&mut packet, None).await?;
            let (header, data) = crate::protocol::Header::decode(&packet[..n])?;
            assert_eq!((header.sequence, header.frame), (0, 0));
            assert_eq!(data, [0, 0, 1, 0x65, 7]);
            conn.close().await?;
            assert_eq!(released.recv().await, Some(()));
            endpoint.close().await;
        }
        stop.send(()).unwrap();
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(12), async {
        tokio::try_join!(server, peer)
    })
    .await
    .unwrap()
    .unwrap();
}

#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn lost_idle_inbox_retries_with_delay_and_can_stop_during_backoff() {
    let keys = Keys::generate();
    let peer = Keys::generate().public_key();
    let offline = || {
        let mut m = Mailbox::empty(keys.clone(), peer, false);
        m.instance = Some(session_id().unwrap());
        Inbox::Manual(Box::new(m))
    };
    let attempts = std::cell::Cell::new(0);
    let server = crate::session::serve_sessions(
        crate::config::Video::default(),
        offline(),
        true,
        |_| panic!("no authenticated request"),
        async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        },
        || async {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                anyhow::bail!("still offline")
            }
            Ok(offline())
        },
    );
    server.await.unwrap();
    assert_eq!(attempts.get(), 2);
}
#[tokio::test]
async fn protected_startup_and_pool_replacement_never_accept_a_legacy_message() {
    let f = Fixture::new(3).await;
    let a = crate::secure::Identity::generate();
    let b = crate::secure::Identity::generate();
    let ap = crate::secure::Peer::parse(&a.public.to_string()).unwrap();
    let bp = crate::secure::Peer::parse(&b.public.to_string()).unwrap();
    let legacy = Signal::new(session_id().unwrap(), Body::Discover).unwrap();
    let event = seal(&b.keys, a.keys.public_key(), &legacy).unwrap();
    f.stores[0].lock().unwrap().events.push(event);
    let mut am = Mailbox::empty(a.keys.clone(), b.keys.public_key(), true);
    let mut bm = Mailbox::empty(b.keys.clone(), a.keys.public_key(), true);
    am.protection = Some(Arc::new(super::super::Protection {
        identity: a.into(),
        peer: bp,
    }));
    bm.protection = Some(Arc::new(super::super::Protection {
        identity: b.into(),
        peer: ap,
    }));
    let (apath, bpath) = (f.cache("protected-a"), f.cache("protected-b"));
    let (mut am, mut bm) = tokio::try_join!(
        AutoMailbox::start_mailbox(am, &apath, f.network.clone(), f.urls[..2].to_vec(), vec![]),
        AutoMailbox::start_mailbox(bm, &bpath, f.network.clone(), f.urls[..2].to_vec(), vec![])
    )
    .unwrap();
    am.measure(f.urls.clone()).await;
    am.replace().await.unwrap();
    assert!(am.mailbox.protection.is_some());
    let signal = Signal::new(session_id().unwrap(), Body::Discover).unwrap();
    bm.send(&signal).await.unwrap();
    let received = tokio::time::timeout(Duration::from_secs(3), am.receive(None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received.session, signal.session);
    assert_ne!(received.session, legacy.session);
}

#[tokio::test]
async fn private_presence_tracks_busy_shutdown_without_advertising_or_opening_media() {
    use crate::{
        presence::{State, Status},
        secure::Identity,
    };
    let f = Fixture::new(3).await;
    let client = Identity::generate();
    let host = Identity::generate();
    let host_peer = host.public.clone();
    let client_peer = client.public.clone();
    let mut server = f
        .inbox(host.keys.clone(), client.keys.public_key(), "presence-host")
        .await;
    server.mailbox.protection = Some(Arc::new(super::super::Protection {
        identity: host.into(),
        peer: client_peer,
    }));
    let public_lists = f
        .stores
        .iter()
        .map(|s| {
            s.lock()
                .unwrap()
                .events
                .iter()
                .filter(|e| e.kind == Kind::RelayList)
                .count()
        })
        .sum::<usize>();
    let mut server = Inbox::Automatic(Box::new(server));
    let (commands, mut command) = tokio::sync::mpsc::channel(4);
    let serving = tokio::spawn(async move {
        server.presence(State::Online).await;
        let unrelated = session_id().unwrap();
        loop {
            tokio::select! {
                msg=server.receive(Some(&unrelated))=>panic!("presence leaked to session: {}",msg.err().map_or_else(||"unexpected signal".into(),|e|e.to_string())),
                Some(state)=command.recv()=>{server.presence(state).await;if state==State::Offline{return;}}
            }
        }
    });
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<crate::presence::Entry>>(8);
    let network = f.network.clone();
    let anchors = f.urls[..2].to_vec();
    let watching = tokio::spawn(async move {
        presence_network::monitor_using(client, vec![host_peer], network, anchors, |snapshot| {
            tx.try_send(snapshot).is_ok()
        })
        .await
    });
    async fn wait(
        rx: &mut tokio::sync::mpsc::Receiver<Vec<crate::presence::Entry>>,
        expected: Status,
    ) {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let entries = rx.recv().await.unwrap();
                if entries.iter().any(|e| e.status == expected) {
                    return;
                }
            }
        })
        .await
        .unwrap();
    }
    wait(&mut rx, Status::Online).await;
    commands.send(State::Busy).await.unwrap();
    wait(&mut rx, Status::Busy).await;
    commands.send(State::Offline).await.unwrap();
    wait(&mut rx, Status::Offline).await;
    serving.await.unwrap();
    watching.abort();
    assert!(watching.await.unwrap_err().is_cancelled());
    assert_eq!(
        f.stores
            .iter()
            .map(|s| s
                .lock()
                .unwrap()
                .events
                .iter()
                .filter(|e| e.kind == Kind::RelayList)
                .count())
            .sum::<usize>(),
        public_lists,
        "presence must not overwrite session inbox advertisements"
    );
}

#[tokio::test]
async fn paired_presence_query_is_out_of_band_and_duplicate_queries_are_rate_limited() {
    let f = Fixture::new(3).await;
    let client = crate::secure::Identity::generate();
    let host = crate::secure::Identity::generate();
    let mut cm = Mailbox::empty(client.keys.clone(), host.keys.public_key(), false);
    let mut hm = Mailbox::empty(host.keys.clone(), client.keys.public_key(), false);
    cm.protection = Some(Arc::new(super::super::Protection {
        peer: host.public.clone(),
        identity: Arc::new(client),
    }));
    hm.protection = Some(Arc::new(super::super::Protection {
        peer: cm.protection.as_ref().unwrap().identity.public.clone(),
        identity: Arc::new(host),
    }));
    hm.instance = Some(session_id().unwrap());
    assert!(
        cm.attach(0, f.network.open(&f.urls[0]).await.unwrap())
            .await
    );
    assert!(
        hm.attach(0, f.network.open(&f.urls[0]).await.unwrap())
            .await
    );
    let mut server = Inbox::Manual(Box::new(hm));
    server.presence(crate::presence::State::Busy).await;
    let query = Signal::new(session_id().unwrap(), Body::PresenceQuery).unwrap();
    let session = session_id().unwrap();
    let server_task = async {
        let signal = server.receive(Some(&session)).await.unwrap();
        assert!(matches!(signal.body, Body::Reject));
        let p = server
            .mailbox_mut()
            .presence
            .as_ref()
            .unwrap()
            .lock()
            .unwrap();
        assert_eq!(p.sequence_for_test(), 2);
    };
    let client_task = async {
        cm.send(&query).await.unwrap();
        let answer = cm.receive(Some(&query.session)).await.unwrap();
        assert!(
            matches!(answer.body,Body::Presence{lease} if lease.status==crate::presence::State::Busy)
        );
        cm.send(&query).await.unwrap();
        cm.send(&Signal::new(session.clone(), Body::Reject).unwrap())
            .await
            .unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(server_task, client_task);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn early_presence_flood_cannot_displace_a_correlated_session_reply() {
    let f = Fixture::new(3).await;
    let client = Keys::generate();
    let host = Keys::generate();
    let mut inbox = f
        .inbox(client.clone(), host.public_key(), "presence-ack-buffer")
        .await;
    let now = unix_seconds().unwrap();
    inbox.cache.peer = Some(policy::announce(&host, &[f.urls[0].clone()], now + 5).unwrap());
    inbox.peer_observed = true;
    let instance = session_id().unwrap();
    let request = Signal::new(session_id().unwrap(), Body::Reject).unwrap();
    let reply = Signal::new(request.session.clone(), Body::Unavailable).unwrap();
    let mut early = Vec::new();
    for sequence in 1..=12 {
        let mut heartbeat = Signal::new(
            session_id().unwrap(),
            Body::Presence {
                lease: crate::presence::Lease {
                    host_instance: instance.clone(),
                    status: crate::presence::State::Online,
                    timestamp: now,
                    expires: now + crate::presence::TTL,
                    sequence,
                },
            },
        )
        .unwrap();
        heartbeat.expires = now + crate::presence::TTL;
        early.push(seal(&host, client.public_key(), &heartbeat).unwrap());
    }
    early.push(seal(&host, client.public_key(), &reply).unwrap());
    f.stores[0].lock().unwrap().early_replies = early;
    tokio::time::timeout(Duration::from_secs(2), inbox.send(&request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        inbox.pending.len(),
        1,
        "presence exhausted the bounded offer/answer queue"
    );
    assert!(matches!(
        inbox.receive(Some(&request.session)).await.unwrap().body,
        Body::Unavailable
    ));
    inbox.buffer_signal(Box::new(
        Signal::new(session_id().unwrap(), Body::PresenceQuery).unwrap(),
    ));
    assert!(inbox.pending.is_empty());
}

#[tokio::test]
async fn maintenance_returns_the_same_locked_mailbox_after_cancellation() {
    let f = Fixture::new(3).await;
    let peer = Keys::generate().public_key();
    let mut auto = f.inbox(Keys::generate(), peer, "maintenance").await;
    auto.mailbox.locked_peer = Some(peer);
    auto.mailbox
        .seen
        .push_back(("fixture".into(), unix_seconds().unwrap() + 60));
    let mut owner = SessionInbox::new(Inbox::Automatic(Box::new(auto)));
    owner.maintain().await;
    assert!(owner.local.is_none());
    assert!(!owner.task.as_ref().unwrap().is_finished());
    let mut inbox = owner.finish().await.unwrap();
    assert_eq!(inbox.mailbox_mut().locked_peer, Some(peer));
    assert!(inbox.mailbox_mut().seen.iter().any(|(s, _)| s == "fixture"));
    let mut next = SessionInbox::new(inbox);
    next.maintain().await;
    assert!(next.task.is_some());
    next.task.as_ref().unwrap().abort();
    assert_eq!(
        next.finish().await.unwrap().mailbox_mut().locked_peer,
        Some(peer)
    );

    let mut manual = SessionInbox::new(Inbox::Manual(Box::new(Mailbox::empty(
        Keys::generate(),
        peer,
        false,
    ))));
    manual.maintain().await;
    assert!(manual.task.is_none());
    assert!(matches!(manual.finish().await, Ok(Inbox::Manual(_))));
}
