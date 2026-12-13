//! Bounded automatic-relay policy. Monitoring is a hint, never authorization
//! or evidence of current local reachability. Native WebRTC does not use this.
use anyhow::{ensure, Result};
use nostr::prelude::*;
use std::{collections::BTreeSet, net::IpAddr};

pub(crate) const TARGET: usize = 10;
pub(crate) const MAX_CANDIDATES: usize = 64;
pub(crate) const BOOTSTRAPS: [&str; 3] = [
    "wss://relay.primal.net/",
    "wss://nostr-01.yakihonne.com/",
    "wss://relay.coinos.io/",
];
pub(crate) const CATALOGUES: [&str; 3] = [
    "wss://relay.nostr.watch/",
    "wss://relaypag.es/",
    "wss://monitorlizard.nostr1.com/",
];

pub(crate) fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 192 && (b == 0 || (b == 88 && ip.octets()[2] == 99)))
                && !(a == 198 && (18..=19).contains(&b))
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return public_ip(IpAddr::V4(mapped));
            }
            let parts = ip.segments();
            // Well-known NAT64 is accepted only for a public embedded IPv4.
            if parts[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return public_ip(
                    std::net::Ipv4Addr::new(
                        (parts[6] >> 8) as u8,
                        parts[6] as u8,
                        (parts[7] >> 8) as u8,
                        parts[7] as u8,
                    )
                    .into(),
                );
            }
            // Conservative public-server policy per IANA special-purpose
            // registries: protocol assignments and transition space are not
            // automatically treated as ordinary Internet relay destinations.
            parts[0] & 0xe000 == 0x2000
                && !(parts[0] == 0x2001 && (parts[1] < 0x200 || parts[1] == 0xdb8))
                && parts[0] != 0x2002
                && !(parts[0] == 0x3fff && parts[1] & 0xf000 == 0)
        }
    }
}

pub(crate) fn relay_url(raw: &str) -> Result<String> {
    ensure!(raw.len() <= 1024, "relay URL exceeds limit");
    let url = url::Url::parse(raw)?;
    ensure!(
        url.scheme() == "wss"
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.query().is_none(),
        "automatic relays require credential-free public WSS URLs"
    );
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ensure!(public_ip(ip.into()), "relay address is not public"),
        Some(url::Host::Ipv6(ip)) => ensure!(public_ip(ip.into()), "relay address is not public"),
        Some(url::Host::Domain(host)) => ensure!(
            host.contains('.') && !host.ends_with(".localhost") && !host.ends_with(".local"),
            "relay hostname is not public"
        ),
        None => anyhow::bail!("relay hostname is missing"),
    }
    Ok(url.into())
}

pub(crate) fn inbox_list(event: &Event, author: PublicKey, now: u64) -> Result<Vec<String>> {
    ensure!(
        event.as_json().len() <= crate::signaling::MAX_SIGNAL
            && event.tags.len() <= 64
            && event.kind == Kind::RelayList
            && event.pubkey == author
            && event.created_at.as_secs() <= now.saturating_add(300),
        "invalid peer relay-list envelope"
    );
    event.verify()?;
    let mut urls = Vec::new();
    for tag in event.tags.iter().map(Tag::as_slice) {
        if tag.len() < 2 || tag[0] != "r" || (tag.len() > 2 && tag[2] != "read") {
            continue;
        }
        if let Ok(url) = relay_url(&tag[1]) {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        if urls.len() == TARGET {
            break;
        }
    }
    // A newer signed empty list revokes an older list. Callers must not fall
    // back to a stale cached advertisement in that case.
    Ok(urls)
}

// Test fixture for ordinary third-party NIP-65 lists without our optional tag.
#[cfg(test)]
pub(crate) fn announce(keys: &Keys, urls: &[String], now: u64) -> Result<Event> {
    announcement(keys, urls, now, None)
}
pub(crate) fn announce_instance(
    keys: &Keys,
    urls: &[String],
    now: u64,
    instance: &str,
) -> Result<Event> {
    crate::signaling::validate_instance(instance)?;
    announcement(keys, urls, now, Some(instance))
}
fn announcement(keys: &Keys, urls: &[String], now: u64, instance: Option<&str>) -> Result<Event> {
    ensure!(
        !urls.is_empty() && urls.len() <= TARGET,
        "invalid inbox relay count"
    );
    let mut tags = urls
        .iter()
        .map(|raw| relay_url(raw).map(|url| Tag::custom("r", [url])))
        .collect::<Result<Vec<_>>>()?;
    if let Some(instance) = instance {
        tags.push(Tag::custom("evoparseq-instance", [instance]));
    }
    Ok(EventBuilder::new(Kind::RelayList, "")
        .tags(tags)
        .custom_created_at(Timestamp::from(now))
        .finalize(keys)?)
}
pub(crate) fn host_instance(event: &Event, peer: PublicKey, now: u64) -> Result<String> {
    inbox_list(event, peer, now)?;
    let mut instances = event
        .tags
        .iter()
        .map(Tag::as_slice)
        .filter(|tag| tag.first().is_some_and(|name| name == "evoparseq-instance"));
    let tag = instances
        .next()
        .ok_or_else(|| anyhow::anyhow!("peer does not advertise an EvoParseq host instance"))?;
    ensure!(
        tag.len() == 2 && instances.next().is_none(),
        "invalid host instance advertisement"
    );
    crate::signaling::validate_instance(&tag[1])?;
    Ok(tag[1].clone())
}

pub(crate) fn monitor_candidate(event: &Event, now: u64) -> Result<String> {
    ensure!(
        event.as_json().len() <= crate::signaling::MAX_SIGNAL
            && event.tags.len() <= 128
            && event.kind.as_u16() == 30166
            && event.created_at.as_secs() <= now.saturating_add(300)
            && now.saturating_sub(event.created_at.as_secs()) <= 86_400,
        "stale or invalid relay monitor event"
    );
    event.verify()?;
    let mut target = None;
    for tag in event.tags.iter().map(Tag::as_slice) {
        if tag.len() < 2 {
            continue;
        }
        if tag[0] == "d" {
            ensure!(target.is_none(), "duplicate relay address");
            target = Some(relay_url(&tag[1])?);
        }
        if tag[0] == "n" {
            ensure!(tag[1] == "clearnet", "unsupported relay network");
        }
        if tag[0] == "R" {
            ensure!(
                !["auth", "payment", "pow", "writes"].contains(&tag[1].as_str()),
                "monitor reports restricted relay"
            );
        }
        if tag[0] == "k" {
            ensure!(tag[1] != "!1059", "monitor reports gift wraps rejected");
        }
    }
    target.ok_or_else(|| anyhow::anyhow!("monitor omitted relay address"))
}

/// Healthy shared bootstrap paths have priority over independently optimal ping.
/// The remaining slots contain the fastest locally measured candidates. Unknown
/// or stale monitoring latency never becomes a fabricated local measurement.
pub(crate) fn ranked_pool(healthy: &[(String, u64)], anchors: &[String]) -> Vec<String> {
    let mut candidates = healthy.to_vec();
    candidates.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let mut seen = BTreeSet::new();
    candidates
        .iter()
        .filter(|(url, _)| anchors.contains(url))
        .chain(candidates.iter().filter(|(url, _)| !anchors.contains(url)))
        .filter(|(url, _)| seen.insert(url))
        .map(|(url, _)| url.clone())
        .take(TARGET)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_host_instance_tag_requires_pinned_author_one_valid_nonce_and_valid_envelope() {
        let keys = Keys::generate();
        let now = crate::signaling::unix_seconds().unwrap();
        let instance = crate::signaling::session_id().unwrap();
        let urls = vec!["wss://one.example/".into()];
        let event = announce_instance(&keys, &urls, now, &instance).unwrap();
        assert_eq!(
            host_instance(&event, keys.public_key(), now).unwrap(),
            instance
        );
        assert!(host_instance(&event, Keys::generate().public_key(), now).is_err());
        assert!(host_instance(
            &announce(&keys, &urls, now).unwrap(),
            keys.public_key(),
            now
        )
        .is_err());
        for tags in [
            vec![Tag::custom("evoparseq-instance", ["bad"])],
            vec![
                Tag::custom("evoparseq-instance", [instance.as_str()]),
                Tag::custom("evoparseq-instance", [instance.as_str()]),
            ],
            vec![Tag::custom(
                "evoparseq-instance",
                [instance.as_str(), "extra"],
            )],
        ] {
            let event = EventBuilder::new(Kind::RelayList, "")
                .tags(tags)
                .finalize(&keys)
                .unwrap();
            assert!(host_instance(&event, keys.public_key(), now).is_err());
        }
        assert!(announce_instance(&keys, &urls, now, "").is_err());
        assert!(crate::signaling::validate_instance(&"z".repeat(32)).is_err());
    }
    #[test]
    fn public_urls_exclude_credentials_private_targets_and_dns_search_names() {
        for raw in [
            "ws://example.com",
            "wss://u:p@example.com",
            "wss://example.com/#fragment",
            "wss://example.com/?token=secret",
            "wss://localhost",
            "wss://internal.local",
            "wss://singlelabel",
            "wss://127.0.0.1",
            "wss://10.1.2.3",
            "wss://100.64.0.1",
            "wss://192.0.0.1",
            "wss://198.18.0.1",
            "wss://203.0.113.1",
            "wss://224.0.0.1",
            "wss://[::1]",
            "wss://[::ffff:127.0.0.1]",
            "wss://[fc00::1]",
            "wss://[2001:db8::1]",
            "wss://[2001:2::1]",
            "wss://[2002:7f00:1::1]",
            "wss://[3fff::1]",
            "wss://[64:ff9b::a00:1]",
        ] {
            assert!(relay_url(raw).is_err(), "{raw}");
        }
        assert_eq!(
            relay_url("wss://EXAMPLE.com:443").unwrap(),
            "wss://example.com/"
        );
        for raw in [
            "wss://8.8.8.8",
            "wss://[2606:4700:4700::1111]",
            "wss://[::ffff:8.8.8.8]",
            "wss://[64:ff9b::808:808]",
        ] {
            assert!(relay_url(raw).is_ok());
        }
        assert!(relay_url(&format!("wss://{}.com", "a".repeat(1024))).is_err());
    }
    #[test]
    fn signed_inboxes_use_only_the_pinned_author_and_readable_public_relays() {
        let keys = Keys::generate();
        let other = Keys::generate();
        let now = 1000;
        let urls = vec!["wss://one.example/".into(), "wss://two.example/".into()];
        let event = announce(&keys, &urls, now).unwrap();
        assert_eq!(inbox_list(&event, keys.public_key(), now).unwrap(), urls);
        assert!(inbox_list(&event, other.public_key(), now).is_err());
        assert!(inbox_list(&event, keys.public_key(), 1).is_err());
        let mut tampered = event.clone();
        tampered.content = "changed".into();
        assert!(inbox_list(&tampered, keys.public_key(), now).is_err());
        let tagged = EventBuilder::new(Kind::RelayList, "")
            .custom_created_at(Timestamp::from(now))
            .tags([
                Tag::custom("r", ["wss://write.example", "write"]),
                Tag::custom("r", ["wss://read.example", "read"]),
                Tag::custom("r", ["wss://read.example", "read"]),
                Tag::custom("r", ["wss://127.0.0.1"]),
            ])
            .finalize(&keys)
            .unwrap();
        assert_eq!(
            inbox_list(&tagged, keys.public_key(), now).unwrap(),
            ["wss://read.example/"]
        );
        assert!(announce(&keys, &[], now).is_err());
        assert!(announce(&keys, &vec!["wss://one.example/".into(); 11], now).is_err());
    }
    #[test]
    fn monitor_hints_are_signed_fresh_and_never_promoted_to_health_or_ping_proof() {
        let keys = Keys::generate();
        let now = 100_000;
        let make = |tags| {
            EventBuilder::new(Kind::Custom(30166), "")
                .custom_created_at(Timestamp::from(now))
                .tags(tags)
                .finalize(&keys)
                .unwrap()
        };
        let base = vec![
            Tag::custom("d", ["wss://one.example"]),
            Tag::custom("n", ["clearnet"]),
        ];
        let event = make(base.clone());
        assert_eq!(
            monitor_candidate(&event, now).unwrap(),
            "wss://one.example/"
        );
        assert!(monitor_candidate(&event, now + 86_401).is_err());
        assert!(monitor_candidate(&event, now - 301).is_err());
        for tag in [
            Tag::custom("R", ["auth"]),
            Tag::custom("R", ["payment"]),
            Tag::custom("R", ["pow"]),
            Tag::custom("R", ["writes"]),
            Tag::custom("k", ["!1059"]),
            Tag::custom("n", ["tor"]),
            Tag::custom("d", ["wss://other.example"]),
        ] {
            let mut tags = base.clone();
            tags.push(tag);
            assert!(monitor_candidate(&make(tags), now).is_err());
        }
        assert!(monitor_candidate(&make(vec![]), now).is_err());
    }
    #[test]
    fn ten_slots_preserve_common_bootstraps_then_rank_actual_local_samples() {
        let mut healthy = (0..15)
            .map(|i| (format!("wss://relay-{i}.example/"), i as u64 + 1))
            .collect::<Vec<_>>();
        let anchors = vec![healthy[14].0.clone(), healthy[13].0.clone()];
        healthy.push(healthy[0].clone());
        let selected = ranked_pool(&healthy, &anchors);
        assert_eq!(selected.len(), TARGET);
        assert!(anchors.iter().all(|url| selected.contains(url)));
        assert!(selected.contains(&healthy[0].0));
        assert!(!selected.contains(&healthy[12].0));
        healthy.retain(|(url, _)| url != &anchors[0]);
        assert!(!ranked_pool(&healthy, &anchors).contains(&anchors[0]));
        assert!(ranked_pool(&[], &anchors).is_empty());
    }
}
