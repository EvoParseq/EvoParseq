// The only request is a fixed public URL. No peer data leaves this process.
use evoparseq_core::control::{Panel, RelayNodes};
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

fn pending(panel: &Panel) -> Option<RelayNodes> {
    if panel.tailcat_names.get().is_some()
        || panel.tailcat.lock().unwrap().as_ref()?.region_id.is_none()
    {
        return None;
    }
    panel.tailcat_nodes.lock().unwrap().take()
}

// Runs on the desktop executor, never on a media or route-probing task.
pub(super) fn refresh(panel: &Arc<Panel>) -> iced::Task<super::app::Message> {
    let Some(nodes) = pending(panel) else {
        return iced::Task::none();
    };
    let weak = Arc::downgrade(panel);
    iced::Task::perform(
        async move {
            let Some(map) = fetch().await else {
                return;
            };
            let Some(panel) = weak.upgrade() else {
                return;
            };
            let names = nodes
                .into_iter()
                .filter_map(|(id, hosts)| Some((id, map.lookup(&hosts)?)))
                .collect();
            let _ = panel.tailcat_names.set(names);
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
    fn lookup_only_starts_once_for_an_observed_relay() {
        let panel = Panel::default();
        *panel.tailcat_nodes.lock().unwrap() = Some([(1, vec!["example".to_string()])].into());
        assert!(pending(&panel).is_none());
        *panel.tailcat.lock().unwrap() = Some(evoparseq_core::control::TailcatStatus {
            method: "DERP",
            region_id: Some(1),
            detail_label: "DERP region",
            detail: "#1".into(),
            updated: std::time::Instant::now(),
        });
        assert!(pending(&panel).is_some());
        assert!(pending(&panel).is_none());
    }
}
