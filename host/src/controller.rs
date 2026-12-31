//! Bounded local controller protocol. No private identity export or launch/path commands.
use evoparseq_core::host_status::{Signaling, Snapshot};
use serde::{Deserialize, Serialize};
pub const MAX_MESSAGE: usize = 4096;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Status {},
    Report { report: WorkerReport },
    PublicKey {},
    Pair { key: String },
    Connect {},
    Disconnect {},
    Reconnect {},
    Autostart { enabled: bool },
    Spectator { enabled: bool },
    PortMapping { enabled: bool },
    Diagnostics { enabled: bool },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    #[serde(default)]
    pub product_version: String,
    pub version: u8,
    pub signaling: Signaling,
    pub session_active: bool,
    pub configured: bool,
    pub desired: bool,
    pub startup: Option<bool>,
    #[serde(default)]
    pub diagnostics: Option<bool>,
    #[serde(default)]
    pub spectator: Option<bool>,
    #[serde(default)]
    pub port_mapping: Option<bool>,
    pub known: bool,
    pub public_key: String,
    pub peer: String,
    pub error: Option<String>,
}
impl Reply {
    pub fn label(&self) -> &'static str {
        if !self.configured {
            "Waiting for client pairing"
        } else if !self.known {
            "Host status unavailable"
        } else {
            Snapshot {
                signaling: self.signaling,
                session_active: self.session_active,
            }
            .label()
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkerReport {
    pub pid: u32,
    pub signaling: Signaling,
    pub session_active: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub version: u8,
    pub owner: String,
    pub connect: bool,
}
impl Policy {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.version == 1, "Unsupported host control policy");
        super::ipc::validate_sid(&self.owner)
    }
}
pub fn read_limited<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> anyhow::Result<T> {
    use std::io::Read;
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_MESSAGE as u64 + 1)
        .read_to_end(&mut data)?;
    anyhow::ensure!(data.len() <= MAX_MESSAGE, "Host state exceeds limit");
    Ok(serde_json::from_slice(&data)?)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn controller_has_no_ambient_file_or_process_capability() {
        for request in [
            Request::Report {
                report: WorkerReport {
                    pid: 7,
                    signaling: Signaling::Connecting,
                    session_active: false,
                },
            },
            Request::Status {},
            Request::PublicKey {},
            Request::Pair {
                key: "public fixture".into(),
            },
            Request::Connect {},
            Request::Disconnect {},
            Request::Reconnect {},
            Request::Autostart { enabled: true },
            Request::Spectator { enabled: true },
            Request::PortMapping { enabled: true },
            Request::Diagnostics { enabled: false },
        ] {
            let bytes = serde_json::to_vec(&request).unwrap();
            assert!(bytes.len() < MAX_MESSAGE);
            let _: Request = serde_json::from_slice(&bytes).unwrap();
        }
        for invalid in [
            r#"{"action":"launch","path":"cmd.exe"}"#,
            r#"{"action":"connect","path":"outside.json"}"#,
            r#"{"action":"private_key"}"#,
            r#"{"action":"diagnostics","enabled":true,"path":"outside.json"}"#,
        ] {
            assert!(serde_json::from_str::<Request>(invalid).is_err());
        }
        let mut reply = Reply {
            product_version: evoparseq_core::updates::version().into(),
            version: 1,
            signaling: Signaling::Disconnected,
            session_active: false,
            configured: false,
            desired: true,
            startup: Some(true),
            diagnostics: None,
            spectator: None,
            port_mapping: None,
            known: true,
            public_key: String::new(),
            peer: String::new(),
            error: None,
        };
        assert_eq!(reply.label(), "Waiting for client pairing");
        reply.configured = true;
        assert_eq!(reply.label(), "Nostr disconnected");
    }
    #[test]
    fn protected_state_has_strict_version_size_and_schema_bounds() {
        let root = std::env::temp_dir().join(format!(
            "evo-policy-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("policy.json");
        assert!(read_limited::<Policy>(&path).is_err());
        let mut policy = Policy {
            version: 1,
            owner: super::super::ipc::current_sid().unwrap(),
            connect: true,
        };
        policy.validate().unwrap();
        super::super::platform::atomic_json(&path, &policy).unwrap();
        let restored: Policy = read_limited(&path).unwrap();
        assert_eq!(restored.owner, policy.owner);
        assert!(restored.connect);
        policy.version = 2;
        assert!(policy.validate().is_err());
        policy.version = 1;
        policy.owner = "not a sid".into();
        assert!(policy.validate().is_err());
        for data in [
            vec![b' '; MAX_MESSAGE + 1],
            b"{}".to_vec(),
            b"null".to_vec(),
        ] {
            std::fs::write(&path, data).unwrap();
            assert!(read_limited::<Policy>(&path).is_err());
        }
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
