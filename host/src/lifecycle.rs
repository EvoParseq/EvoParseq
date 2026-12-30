//! Pairing/control models for the service-owned SYSTEM profile. The tray uses
//! authenticated local IPC; it never reads or decrypts this private identity.
use anyhow::{ensure, Result};
use std::path::{Path, PathBuf};

pub fn parse_peers(text: &str) -> Result<Vec<String>> {
    let peers: Vec<_> = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(evoparseq_core::config::MAX_PEERS + 1)
        .map(evoparseq_core::pairing_qr::pairing_text)
        .map(|s| evoparseq_core::secure::Peer::parse(s).map(|p| p.to_string()))
        .collect::<Result<_>>()?;
    ensure!(
        !peers.is_empty(),
        "At least one permitted client key is required"
    );
    evoparseq_core::config::validate_peers(&peers[0], &peers[1..])?;
    Ok(peers)
}

#[derive(Clone)]
pub struct Profile {
    pub root: PathBuf,
}
impl Profile {
    pub fn spectator(&self) -> PathBuf {
        self.root.join("spectator.enabled")
    }
    pub fn mapping_permission(&self) -> PathBuf {
        self.root.join("port-mapping.enabled")
    }
    pub fn identity(&self) -> PathBuf {
        self.root.join("host-identity-p384.dpapi")
    }
    pub fn settings(&self) -> PathBuf {
        self.root.join("host-settings.json")
    }
    pub fn public_key(&self) -> Result<String> {
        std::fs::create_dir_all(&self.root)?;
        let identity = self.identity();
        match std::fs::metadata(&identity) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                evoparseq_core::identity::create(&identity)?;
            }
            Err(e) => return Err(e.into()),
        }
        evoparseq_core::identity::public_pairing_key(&identity)
    }
    pub fn pair(&self, key: &str) -> Result<()> {
        let peers = parse_peers(key)?;
        self.public_key()?;
        let bytes = serde_json::to_vec_pretty(
            &serde_json::json!({"identity":self.identity(),"peer":peers[0],"peers":&peers[1..]}),
        )?;
        let temporary = self.root.join(format!(
            "pair-{}.json",
            evoparseq_core::signaling::session_id()?
        ));
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        let result: Result<()> = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temporary, self.settings())?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    }
    pub fn load(&self) -> Result<Option<evoparseq_core::config::Settings>> {
        if !self.settings().try_exists()? {
            return Ok(None);
        }
        let settings = evoparseq_core::config::Settings::read_host(&self.settings())?;
        ensure!(
            settings.identity == self.identity(),
            "Host profile identity must stay in its own user directory"
        );
        Ok(Some(settings))
    }
    pub fn peer(&self) -> Result<String> {
        Ok(self.load()?.map_or_else(String::new, |s| {
            std::iter::once(s.peer)
                .chain(s.peers)
                .collect::<Vec<_>>()
                .join("\r\n")
        }))
    }
}
pub fn validate_event_name(name: &str) -> Result<()> {
    let suffix = name
        .strip_prefix("Global\\EvoParseq.Host.Stop.")
        .unwrap_or("");
    ensure!(
        suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid worker stop event"
    );
    Ok(())
}
pub fn worker_command(executable: &Path, event: &str) -> Result<String> {
    validate_event_name(event)?;
    let path = executable
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Executable path is not valid Unicode"))?;
    ensure!(
        !path.contains(['"', '\0']) && executable.is_absolute(),
        "Invalid service executable path"
    );
    Ok(format!("\"{path}\" worker {event}"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multiple_permitted_clients_are_explicit_unique_and_bounded() {
        let keys: Vec<_> = (0..evoparseq_core::config::MAX_PEERS)
            .map(|_| {
                evoparseq_core::secure::Identity::generate()
                    .public
                    .to_string()
            })
            .collect();
        assert_eq!(
            parse_peers(&format!("\n{}\n", keys.join("\r\n"))).unwrap(),
            keys
        );
        let message = format!("EvoParseq public key: {}", keys[0]);
        assert_eq!(
            parse_peers(&format!("{message}\r\n{}", keys[1])).unwrap(),
            keys[..2]
        );
        for value in [
            format!("{message}\n{}", keys[0]),
            format!("{message}!"),
            String::new(),
            "invalid".into(),
            format!("{}\n{}", keys[0], keys[0]),
            format!(
                "{}\n{}",
                keys.join("\n"),
                evoparseq_core::secure::Identity::generate().public
            ),
        ] {
            assert!(parse_peers(&value).is_err());
        }
    }
    #[test]
    fn commands_and_launch_arguments_are_bounded_and_do_not_contain_pairing_secrets() {
        let event = format!("Global\\EvoParseq.Host.Stop.{}", "a".repeat(32));
        assert!(worker_command(
            Path::new(r"C:\Program Files\EvoParseqHost\evoparseq-host.exe"),
            &event
        )
        .unwrap()
        .ends_with(&event));
        for invalid in [
            "Global\\other",
            "Local\\EvoParseq.Host.Stop.123",
            "bad\0path",
        ] {
            assert!(validate_event_name(invalid).is_err());
        }
        assert!(worker_command(Path::new("relative.exe"), &event).is_err());
        assert!(worker_command(Path::new("C:\\bad\"path.exe"), &event).is_err());
    }
    #[test]
    fn pairing_uses_an_isolated_user_identity_and_preserves_it_across_peer_changes() {
        let root = std::env::temp_dir().join(format!(
            "evo-host-profile-{}",
            evoparseq_core::signaling::session_id().unwrap()
        ));
        let p = Profile { root: root.clone() };
        assert!(p.load().unwrap().is_none());
        assert_eq!(p.peer().unwrap(), "");
        assert!(p.pair("not-a-pairing-key").is_err());
        assert!(!p.identity().exists());
        let key = p.public_key().unwrap();
        let identity = std::fs::read(p.identity()).unwrap();
        assert_eq!(p.public_key().unwrap(), key);
        for _ in 0..2 {
            let peer = evoparseq_core::secure::Identity::generate()
                .public
                .to_string();
            p.pair(&peer).unwrap();
            assert_eq!(p.peer().unwrap(), peer);
            assert_eq!(std::fs::read(p.identity()).unwrap(), identity);
        }
        std::fs::write(p.settings(),serde_json::to_vec(&serde_json::json!({"identity":"outside.dpapi","peer":evoparseq_core::secure::Identity::generate().public.to_string()})).unwrap()).unwrap();
        assert!(p.load().is_err());
        std::fs::remove_file(p.settings()).unwrap();
        std::fs::remove_file(p.identity()).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
