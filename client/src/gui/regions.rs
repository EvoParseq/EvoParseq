// The only request is a fixed public URL. No peer data leaves this process.
use evoparseq_core::control::{Panel, RelayDirectory};
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc, time::Duration};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Directory {
    regions: HashMap<String, Region>,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Region {
    region_name: String,
    region_code: String,
    nodes: Vec<Node>,
}
#[derive(Deserialize)]
struct Node {
    #[serde(rename = "HostName")]
    host: String,
}

impl Directory {
    fn lookup(&self, names: &[String]) -> Option<String> {
        if names.is_empty() {
            return None;
        }
        let mut matches = self.regions.values().filter(|region| {
            region
                .nodes
                .iter()
                .any(|node| names.iter().any(|n| n.eq_ignore_ascii_case(&node.host)))
        });
        let r = matches.next()?;
        if matches.next().is_some()
            || !names.iter().all(|n| {
                r.nodes
                    .iter()
                    .any(|node| n.eq_ignore_ascii_case(&node.host))
            })
        {
            return None;
        }
        let code = &r.region_code;
        let city = r.region_name.trim();
        if code.len() != 3
            || !code.bytes().all(|c| c.is_ascii_alphabetic())
            || city.is_empty()
            || city.len() > 48
            || !city
                .chars()
                .all(|c| c.is_alphabetic() || " .-'".contains(c))
        {
            return None;
        }
        Some(format!("{city} ({})", code.to_ascii_uppercase()))
    }
}

async fn fetch() -> Option<Directory> {
    let mut response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .ok()?
        .get("https://tailcat.dev/derpmap.json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > 262144 - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).ok()
}

fn pending(panel: &Panel, now: std::time::Instant) -> Option<Arc<RelayDirectory>> {
    let directory = panel.tailcat_directory.lock().unwrap().clone()?;
    if directory.names.get().is_some() {
        return None;
    }
    directory.nodes.get()?;
    let updated = {
        let status = panel.tailcat.lock().unwrap();
        let sample = status.as_ref()?;
        sample.region_id?;
        sample.updated
    };
    if now.saturating_duration_since(updated) >= Duration::from_secs(3) {
        return None;
    }
    {
        let mut next = directory.retry_after.lock().unwrap();
        if next.is_some_and(|t| now < t) {
            return None;
        }
        // Both intervals exceed the five-second HTTP timeout. Reuse the UI tick,
        // so no timer or background retry runs when Stats is closed.
        let delay = if next.is_none() { 10 } else { 300 };
        *next = Some(now + Duration::from_secs(delay));
    }
    Some(directory)
}

// Only the desktop executor waits for metadata.
pub(super) fn refresh(panel: &Panel) -> iced::Task<super::app::Message> {
    let Some(directory) = pending(panel, std::time::Instant::now()) else {
        return iced::Task::none();
    };
    let weak = Arc::downgrade(&directory);
    iced::Task::perform(
        async move {
            let Some(map) = fetch().await else {
                return;
            };
            let Some(directory) = weak.upgrade() else {
                return;
            };
            let Some(nodes) = directory.nodes.get() else {
                return;
            };
            let names = nodes
                .iter()
                .filter_map(|(&id, hosts)| Some((id, map.lookup(hosts)?)))
                .collect();
            let _ = directory.names.set(names);
        },
        |()| super::app::Message::Tick,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_unique_official_node_match_can_name_a_local_id() {
        let mut map:Directory=serde_json::from_str(r#"{"Regions":{"303":{"RegionName":"Frankfurt","RegionCode":"fra","Nodes":[{"HostName":"tc303a.ipn.dev"}]}}}"#).unwrap();
        let hosts = ["TC303A.ipn.dev".into()];
        assert_eq!(map.lookup(&hosts).as_deref(), Some("Frankfurt (FRA)"));
        assert!(map.lookup(&[]).is_none());
        assert!(map.lookup(&["tc303a.ipn.dev.example".into()]).is_none());
        assert!(map.lookup(&[hosts[0].clone(), "unknown".into()]).is_none());
        map.regions.get_mut("303").unwrap().region_name = "bad\nname".into();
        assert!(map.lookup(&hosts).is_none());
        map.regions.insert(
            "1".into(),
            Region {
                region_name: "Another".into(),
                region_code: "xyz".into(),
                nodes: vec![Node {
                    host: hosts[0].clone(),
                }],
            },
        );
        assert!(map.lookup(&hosts).is_none());
    }
    #[test]
    fn lookup_backs_off_until_fresh_evidence_and_resets_per_session() {
        let now = std::time::Instant::now();
        let panel = Panel::default();
        let directory = Arc::new(RelayDirectory::default());
        directory
            .nodes
            .set([(1, vec!["example".into()])].into())
            .unwrap();
        *panel.tailcat_directory.lock().unwrap() = Some(directory.clone());
        assert!(pending(&panel, now).is_none());
        *panel.tailcat.lock().unwrap() = Some(evoparseq_core::control::TailcatStatus {
            method: "DERP",
            region_id: Some(1),
            detail_label: "DERP region",
            detail: "#1".into(),
            updated: now,
        });
        let old = pending(&panel, now).unwrap();
        assert!(pending(&panel, now).is_none());
        let after = |s| now + Duration::from_secs(s);
        assert!(pending(&panel, after(10)).is_none());
        panel.tailcat.lock().unwrap().as_mut().unwrap().updated = after(10);
        assert!(pending(&panel, after(10)).is_some());
        panel.tailcat.lock().unwrap().as_mut().unwrap().updated = after(309);
        assert!(pending(&panel, after(309)).is_none());
        assert!(pending(&panel, after(310)).is_some());
        panel.tailcat.lock().unwrap().as_mut().unwrap().updated = now;
        let next = Arc::new(RelayDirectory::default());
        *panel.tailcat_directory.lock().unwrap() = Some(next.clone());
        old.names.set([(1, "Old".into())].into()).unwrap();
        assert!(pending(&panel, now).is_none());
        next.nodes
            .set([(1, vec!["different".into()])].into())
            .unwrap();
        assert!(pending(&panel, now).unwrap().names.get().is_none());
    }
}
